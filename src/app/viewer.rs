use super::theme::{action_cursor, panel_card_frame, primary_button, Palette};
use super::{AchlysSyncApp, StageMode};
use crate::adb::read_windows_clipboard_utf8;
use crate::input::{compute_content_rect, NavAction};
use crate::state::backend::{SessionPhase, SessionSnapshot};
use eframe::egui;
use std::time::Duration;

impl AchlysSyncApp {
    pub(super) fn render_mirror_viewer(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
        session_snap: &SessionSnapshot,
        show_clean_stage: bool,
    ) {
        match &session_snap.phase {
            SessionPhase::Active => {
                if !show_clean_stage {
                    egui::Panel::bottom("viewer_controls")
                        .frame(
                            egui::Frame::new()
                                .fill(pal.panel)
                                .inner_margin(egui::Margin::symmetric(12, 8))
                                .stroke(egui::Stroke::new(1.0, pal.border)),
                        )
                        .show(ui, |ui| {
                            self.render_viewer_controls(ui, ctx, pal, session_snap);
                        });
                }

                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::new()
                            .fill(pal.stage)
                            .inner_margin(egui::Margin::same(if show_clean_stage { 0 } else { 8 })),
                    )
                    .show(ui, |ui| {
                        let avail = ui.available_rect_before_wrap();
                        let (frame_w, frame_h) = self.yuv_video_view.display_dims();
                        let (aw, ah) = if frame_w > 0 && frame_h > 0 {
                            (frame_w, frame_h)
                        } else {
                            (
                                session_snap.metrics.video_width,
                                session_snap.metrics.video_height,
                            )
                        };

                        let exit_bar_hovered = if show_clean_stage {
                            self.render_stage_hover_overlay(ctx, pal, avail, aw, ah)
                        } else {
                            false
                        };

                        if self.privacy_shield {
                            if let Some(ref mut ctrl) = self.input_controller {
                                ctrl.release_pointer_if_down();
                            }
                            self.render_privacy_shield_overlay(
                                ui,
                                ctx,
                                pal,
                                show_clean_stage,
                                aw,
                                ah,
                            );
                        } else if self.yuv_video_view.has_frame() && aw > 0 && ah > 0 {
                            let content = compute_content_rect(avail, aw, ah);
                            let content_egui = content.to_egui_rect();
                            let slot = self.session.latest_frame_slot();
                            ui.painter()
                                .add(self.yuv_video_view.paint_callback(content_egui, slot));

                            let response = ui.interact(
                                content_egui,
                                ui.scope_id().with("mirror_surface"),
                                egui::Sense::click_and_drag(),
                            );
                            if response.hovered() && !exit_bar_hovered {
                                ctx.set_cursor_icon(if self.input_locked {
                                    egui::CursorIcon::Default
                                } else {
                                    egui::CursorIcon::PointingHand
                                });
                            }
                            if !exit_bar_hovered {
                                if let Some(ref mut ctrl) = self.input_controller {
                                    ctrl.handle_viewer_input(ui, &response, content, aw, ah);
                                }
                            } else if let Some(ref mut ctrl) = self.input_controller {
                                ctrl.release_pointer_if_down();
                            }
                        } else {
                            ui.centered_and_justified(|ui| {
                                ui.label(
                                    egui::RichText::new("Waiting for first video keyframe...")
                                        .size(14.0)
                                        .color(pal.text_secondary),
                                );
                            });
                        }
                    });
            }
            SessionPhase::Starting(stage) => {
                ui.centered_and_justified(|ui| {
                    ui.vertical_centered(|ui| {
                        ui.spinner();
                        ui.add_space(10.0);
                        ui.label(
                            egui::RichText::new(stage)
                                .size(14.0)
                                .color(pal.text_primary),
                        );
                    });
                });
            }
            SessionPhase::Stopping => {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        egui::RichText::new("Closing mirroring session and cleaning up server...")
                            .size(14.0)
                            .color(pal.text_secondary),
                    );
                });
            }
            SessionPhase::Error(err_msg) => {
                self.render_session_error_state(ui, ctx, pal, err_msg);
            }
            SessionPhase::Idle => {
                self.render_session_idle_state(ui, ctx, pal);
            }
        }
    }

    fn render_stage_hover_overlay(
        &mut self,
        ctx: &egui::Context,
        pal: &Palette,
        avail: egui::Rect,
        aw: u32,
        ah: u32,
    ) -> bool {
        let top_right_zone = egui::Rect::from_min_max(
            egui::pos2((avail.max.x - 440.0).max(avail.min.x), avail.min.y),
            egui::pos2(avail.max.x, avail.min.y + 58.0),
        );
        let hover_top_right = ctx.input(|i| {
            i.pointer
                .hover_pos()
                .is_some_and(|p| top_right_zone.contains(p))
        });
        let intro_visible = self.stage_mode_entered_at.elapsed() < Duration::from_secs(3);
        if intro_visible {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        if !(hover_top_right || intro_visible) {
            return false;
        }

        let area_resp = egui::Area::new(egui::Id::unique("stream_mode_exit_overlay"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-12.0, 10.0))
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(pal.panel)
                    .stroke(egui::Stroke::new(1.5, pal.accent_focus))
                    .corner_radius(egui::CornerRadius::same(8))
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if self.input_locked {
                                ui.label(
                                    egui::RichText::new("Input Locked")
                                        .size(11.5)
                                        .color(pal.status_warn),
                                );
                            }
                            if self.privacy_shield {
                                ui.label(
                                    egui::RichText::new("Privacy On")
                                        .size(11.5)
                                        .color(pal.status_warn),
                                );
                            }
                            if self.stage_mode == StageMode::StreamWindow {
                                if ui
                                    .button("To Back")
                                    .on_hover_text(
                                        "Move mirror window behind other apps (not taskbar-minimized) so OBS Window Capture keeps running live (Ctrl+Shift+H)",
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    self.trigger_background_obs_mode(ctx, aw, ah);
                                }
                                if ui
                                    .button("Minimize")
                                    .on_hover_text(
                                        "Taskbar-minimize window (audio keeps running; use To Back instead if you need OBS video capture while hidden)",
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                                }
                                if ui
                                    .button("Full (F11)")
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    self.set_stage_mode(ctx, StageMode::Fullscreen, aw, ah);
                                }
                            } else if self.stage_mode == StageMode::Fullscreen
                                && ui
                                    .button("Window (F10)")
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                            {
                                self.set_stage_mode(ctx, StageMode::StreamWindow, aw, ah);
                            }

                            let exit_label = match self.stage_mode {
                                StageMode::StreamWindow => "Exit (F10 / Esc)",
                                StageMode::Fullscreen => "Exit (F11 / Esc)",
                                StageMode::Normal => "Back",
                            };
                            let exit_btn = egui::Button::new(
                                egui::RichText::new(exit_label)
                                    .size(12.0)
                                    .color(pal.accent_text),
                            )
                            .fill(pal.accent);
                            if ui
                                .add(exit_btn)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.set_stage_mode(ctx, StageMode::Normal, aw, ah);
                            }
                        });
                    });
            });

        area_resp.response.contains_pointer()
    }

    fn render_privacy_shield_overlay(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
        show_clean_stage: bool,
        aw: u32,
        ah: u32,
    ) {
        ui.centered_and_justified(|ui| {
            panel_card_frame(pal, pal.accent_focus, 1.5, 24).show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.label(
                        egui::RichText::new("Stream Privacy Shield Active")
                            .size(16.0)
                            .strong()
                            .color(pal.text_primary),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(
                            "Phone screen is hidden in viewer while audio & connection remain live.\nPress Ctrl+Shift+B to resume video.",
                        )
                        .size(12.5)
                        .color(pal.text_secondary),
                    );
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui
                            .button("Resume Video")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.privacy_shield = false;
                        }
                        if show_clean_stage
                            && ui
                                .button("Back to Dashboard (Esc)")
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                        {
                            self.set_stage_mode(ctx, StageMode::Normal, aw, ah);
                        }
                    });
                });
            });
        });
    }

    fn render_session_error_state(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
        err_msg: &str,
    ) {
        ui.centered_and_justified(|ui| {
            panel_card_frame(pal, pal.status_err, 1.0, 20).show(ui, |ui| {
                ui.set_max_width(540.0);
                let heading = if self.session.is_ios() {
                    "iPhone mirroring disconnected"
                } else {
                    "Mirroring session stopped with an error"
                };
                ui.colored_label(
                    pal.status_err,
                    egui::RichText::new(heading).size(16.0).strong(),
                );
                ui.add_space(8.0);
                egui::ScrollArea::vertical()
                    .max_height(260.0)
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(err_msg)
                                    .size(12.5)
                                    .color(pal.text_primary),
                            )
                            .wrap(),
                        );
                    });
                if self.session.is_ios() && self.active_ios_device().is_none() {
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new("Waiting for iPhone USB cable to be reconnected...")
                            .size(12.0)
                            .color(pal.text_secondary),
                    );
                }
                if let Some((ok, ref msg)) = self.ddi_import_feedback {
                    ui.add_space(6.0);
                    let color = if ok { pal.status_ok } else { pal.status_err };
                    ui.add(
                        egui::Label::new(egui::RichText::new(msg).size(12.0).color(color)).wrap(),
                    );
                }
                ui.add_space(12.0);
                let is_ddi_error = self.session.is_ios() && err_msg.starts_with("DDI:");
                ui.horizontal_wrapped(|ui| {
                    if self.can_start_active_device()
                        && ui
                            .add(primary_button("Reconnect", pal))
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                    {
                        self.reconnect_active_device(ctx);
                    }
                    if is_ddi_error {
                        let build_version = self
                            .active_ios_device()
                            .map(|d| d.build_version.clone())
                            .unwrap_or_default();
                        let label = if self.ddi_import_busy {
                            "Importing..."
                        } else {
                            "Import DDI Folder..."
                        };
                        if ui
                            .add_enabled(!self.ddi_import_busy, egui::Button::new(label))
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.trigger_ddi_manual_import(ctx.clone(), build_version, false);
                        }
                    }
                    if ui
                        .button("Dismiss")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        self.ios_manual_stop = true;
                        self.ios_reconnect_after = None;
                        self.ddi_import_feedback = None;
                        self.session.clear_error_to_idle();
                    }
                });
            });
        });
    }

    fn render_session_idle_state(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, pal: &Palette) {
        ui.centered_and_justified(|ui| {
            panel_card_frame(pal, pal.border, 1.0, 22).show(ui, |ui| {
                ui.set_max_width(440.0);
                if self.session.is_ios() {
                    if let Some(dev) = self.active_ios_device().cloned() {
                        ui.label(
                            egui::RichText::new(format!("Ready to sync {}", dev.name))
                                .size(17.0)
                                .strong()
                                .color(pal.text_primary),
                        );
                        ui.add_space(6.0);
                        ui.label(
                            egui::RichText::new(format!(
                                "{} (USB) | iOS {} ({}) | H.265 DisplayService",
                                dev.product_type, dev.ios_version, dev.build_version
                            ))
                            .size(13.0)
                            .color(pal.text_secondary),
                        );
                        ui.add_space(14.0);
                        let resp = action_cursor(ui.add(primary_button("Start Mirroring", pal)), true);
                        if resp.clicked() {
                            self.start_mirroring_active_device(ctx);
                        }
                    } else {
                        ui.label(
                            egui::RichText::new("Select a connected iPhone to start")
                                .size(16.0)
                                .strong()
                                .color(pal.text_primary),
                        );
                    }
                } else if let Some(ref dev) = self.discovery.active_device {
                    ui.label(
                        egui::RichText::new(format!("Ready to sync {}", dev.name))
                            .size(17.0)
                            .strong()
                            .color(pal.text_primary),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(format!(
                            "{} ({}) | {} | Target {} FPS",
                            dev.model,
                            dev.transport_label(),
                            self.settings.resolution.label(),
                            self.settings.fps,
                        ))
                        .size(13.0)
                        .color(pal.text_secondary),
                    );
                    ui.add_space(14.0);
                    let can_start = self.startup_warnings.is_empty();
                    let resp = action_cursor(
                        ui.add_enabled(can_start, primary_button("Start Mirroring", pal)),
                        can_start,
                    );
                    if resp.clicked() {
                        self.start_mirroring_active_device(ctx);
                    }
                } else {
                    ui.label(
                        egui::RichText::new("Connect an Android device to start")
                            .size(16.0)
                            .strong()
                            .color(pal.text_primary),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(
                            "Plug in via USB with USB Debugging enabled, or turn on Wireless Debugging to connect without typing any IP.",
                        )
                        .size(13.0)
                        .color(pal.text_secondary),
                    );
                }
            });
        });
    }

    fn render_viewer_controls(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
        session_snap: &SessionSnapshot,
    ) {
        let is_ios = self.session.is_ios();
        let (frame_w, frame_h) = self.yuv_video_view.display_dims();
        let (vw, vh) = if frame_w > 0 && frame_h > 0 {
            (frame_w, frame_h)
        } else {
            (
                session_snap.metrics.video_width,
                session_snap.metrics.video_height,
            )
        };
        let has_ctrl = self.input_controller.is_some();

        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 6.0;

            // Row 1: Device navigation, input/panel toggles, tools, and stage modes.
            // Kept flat inside horizontal_wrapped so every control wraps cleanly down to narrow widths.
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.spacing_mut().item_spacing.y = 4.0;

                // Navigation group (hide Android-only buttons on iOS so every visible button works honestly).
                let nav_items: &[(&str, NavAction)] = if is_ios {
                    &[("Home", NavAction::Home)]
                } else {
                    &[
                        ("Back", NavAction::Back),
                        ("Home", NavAction::Home),
                        ("Recent", NavAction::RecentApps),
                        ("Rotate", NavAction::Rotate),
                    ]
                };
                for &(label, nav) in nav_items {
                    if action_cursor(ui.button(label), has_ctrl).clicked() {
                        if let Some(ref ctrl) = self.input_controller {
                            ctrl.trigger_nav(nav);
                        }
                    }
                }

                // Input & device panel group.
                if !is_ios
                    && ui
                        .checkbox(&mut self.touch_simulation, "Touch drag")
                        .on_hover_text("Simulate finger touch drag instead of mouse cursor")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .changed()
                {
                    if let Some(ref mut ctrl) = self.input_controller {
                        ctrl.set_touch_simulation(self.touch_simulation);
                    }
                }

                let lock_style = if self.input_locked {
                    ToggleStyle::Warn
                } else {
                    ToggleStyle::Inactive
                };
                if toggle_button(ui, lock_style, "Lock", pal, true)
                    .on_hover_text("View-only mode so clicks never hit the device (Ctrl+Shift+L)")
                    .clicked()
                {
                    self.input_locked = !self.input_locked;
                    if let Some(ref mut ctrl) = self.input_controller {
                        ctrl.set_input_locked(self.input_locked);
                    }
                }

                if !is_ios {
                    let privacy_style = if self.privacy_shield {
                        ToggleStyle::Warn
                    } else {
                        ToggleStyle::Inactive
                    };
                    if toggle_button(ui, privacy_style, "Privacy", pal, true)
                        .on_hover_text(
                            "Hide viewer screen instantly during OTP/password entry (Ctrl+Shift+B)",
                        )
                        .clicked()
                    {
                        self.privacy_shield = !self.privacy_shield;
                    }

                    let screen_btn_label = if self.phone_screen_off {
                        "Phone: Off"
                    } else {
                        "Phone: On"
                    };
                    let screen_style = if self.phone_screen_off {
                        ToggleStyle::Warn
                    } else {
                        ToggleStyle::Inactive
                    };
                    if toggle_button(ui, screen_style, screen_btn_label, pal, has_ctrl)
                        .on_hover_text(
                            "Toggle physical Android panel (Off saves battery & heat; On restores display power and runs a wake pulse)",
                        )
                        .clicked()
                    {
                        let next_power_on = self.phone_screen_off;
                        if let Some(ref ctrl) = self.input_controller {
                            ctrl.trigger_display_power(next_power_on);
                            self.phone_screen_off = !self.phone_screen_off;
                        }
                    }
                }

                // Quick tools group.
                if action_cursor(ui.button("Reset"), has_ctrl)
                    .on_hover_text("Request an immediate fresh IDR keyframe if video glitches")
                    .clicked()
                {
                    if let Some(ref ctrl) = self.input_controller {
                        ctrl.trigger_reset_video();
                    }
                }

                if !is_ios
                    && action_cursor(ui.button("Paste"), has_ctrl)
                        .on_hover_text(
                            "Paste current Windows clipboard text into Android (Ctrl+Shift+V)",
                        )
                        .clicked()
                {
                    if let Some(text) = read_windows_clipboard_utf8() {
                        if let Some(ref ctrl) = self.input_controller {
                            ctrl.trigger_set_clipboard(text, true);
                        }
                    }
                }

                // Stage / window mode group.
                if ui
                    .button("Stream")
                    .on_hover_text(
                        "Clean windowed mirror without sidebar/controls for OBS (F10, Esc, Ctrl+Shift+S)",
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    self.set_stage_mode(ctx, StageMode::StreamWindow, vw, vh);
                }

                if ui
                    .button("To Back")
                    .on_hover_text(
                        "OBS Background Mode: place clean mirror window behind other apps so OBS Window Capture stays live (Ctrl+Shift+H)",
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    self.trigger_background_obs_mode(ctx, vw, vh);
                }

                if ui
                    .button("Fullscreen")
                    .on_hover_text(
                        "Borderless fullscreen mirror without title bar (F11, Esc, Ctrl+Shift+F, or hover top-right)",
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    self.set_stage_mode(ctx, StageMode::Fullscreen, vw, vh);
                }

                if vw > 0
                    && vh > 0
                    && ui
                        .button("Fit")
                        .on_hover_text("Resize window cleanly to phone aspect ratio")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                {
                    self.fit_window_to_aspect(ctx, vw, vh);
                }
            });

            // Row 2: Audio controls (Android & iOS), optional Android transport switch, and Perf drawer toggle.
            let alternate_transport = if is_ios {
                None
            } else {
                self.discovery.active_device.as_ref().and_then(|dev| {
                    dev.has_dual_transport()
                        .then(|| {
                            dev.next_alternate_transport(session_snap.metrics.transport_type.into())
                        })
                        .flatten()
                        .map(|(lbl, s, prio)| (lbl, s.to_string(), prio))
                })
            };

            let audio_and_link = |app: &mut Self, ui: &mut egui::Ui| {
                let audio_toggle_label = if app.settings.audio_enabled {
                    "Audio: On"
                } else {
                    "Audio: Off"
                };
                let audio_style = if app.settings.audio_enabled {
                    ToggleStyle::Accent
                } else {
                    ToggleStyle::Inactive
                };
                let audio_hover = if is_ios {
                    "Toggle live iOS system audio forwarding"
                } else {
                    "Toggle live Android audio forwarding (Android 11+)"
                };
                if toggle_button(ui, audio_style, audio_toggle_label, pal, true)
                    .on_hover_text(audio_hover)
                    .clicked()
                {
                    app.settings.audio_enabled = !app.settings.audio_enabled;
                    if app.settings.audio_enabled {
                        app.settings.audio_muted = false;
                    }
                    app.persist_settings();
                    app.session.reload_settings(app.settings.clone());
                }

                if is_ios {
                    egui::ComboBox::from_id_salt("ios_audio_routing_toolbar")
                        .selected_text(app.settings.ios_audio_routing.label())
                        .width(175.0)
                        .show_ui(ui, |ui| {
                            for route in [
                                crate::state::IosAudioRouting::PcOnly,
                                crate::state::IosAudioRouting::PcAndPhone,
                                crate::state::IosAudioRouting::PhoneOnly,
                            ] {
                                let resp = ui.selectable_value(
                                    &mut app.settings.ios_audio_routing,
                                    route,
                                    route.label(),
                                );
                                let resp = if matches!(
                                    route,
                                    crate::state::IosAudioRouting::PcOnly
                                ) {
                                    resp.on_hover_text(
                                        "Menurunkan speaker iPhone ke 0 via HID (audio PC tetap penuh). Saat Stop / ganti mode, volume dinaikkan kembali ke ~50% karena iOS tidak mengizinkan pembacaan volume asal.",
                                    )
                                } else {
                                    resp
                                };
                                if resp.changed() {
                                    app.persist_settings();
                                    app.session.reload_settings(app.settings.clone());
                                }
                            }
                        });
                }

                if app.settings.audio_enabled
                    && (!is_ios || app.settings.ios_audio_routing.plays_on_pc())
                {
                    let mute_label = if app.settings.audio_muted {
                        "Unmute"
                    } else {
                        "Mute"
                    };
                    let mute_style = if app.settings.audio_muted {
                        ToggleStyle::Warn
                    } else {
                        ToggleStyle::Inactive
                    };
                    if toggle_button(ui, mute_style, mute_label, pal, true)
                        .on_hover_text("Mute/unmute stream audio (Ctrl+M)")
                        .clicked()
                    {
                        app.settings.audio_muted = !app.settings.audio_muted;
                        app.session.set_audio_muted(app.settings.audio_muted);
                        app.persist_settings();
                    }

                    ui.scope(|ui| {
                        ui.spacing_mut().slider_width = 76.0;
                        let vol_resp = ui.add(
                            egui::Slider::new(&mut app.settings.audio_volume, 0.0..=1.0)
                                .text("Vol")
                                .custom_formatter(|v, _| format!("{}%", (v * 100.0).round() as i32))
                                .custom_parser(|s| {
                                    s.trim()
                                        .trim_end_matches('%')
                                        .parse::<f64>()
                                        .ok()
                                        .map(|n| (n / 100.0).clamp(0.0, 1.0))
                                }),
                        );
                        if vol_resp.changed() {
                            app.session.set_audio_volume(app.settings.audio_volume);
                        }
                        if vol_resp.drag_stopped() {
                            app.persist_settings();
                        }
                    });
                }

                if let Some((btn_label, ref target_serial, next_prio)) = alternate_transport {
                    if ui
                        .button(btn_label)
                        .on_hover_text("Switch active mirroring transport link")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        app.settings.transport_priority = next_prio;
                        app.persist_settings();
                        app.session.switch_transport(target_serial.clone());
                    }
                }
            };

            let perf_style = if self.show_perf_metrics {
                ToggleStyle::Accent
            } else {
                ToggleStyle::Inactive
            };

            if ui.available_width() >= 640.0 {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    audio_and_link(self, ui);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if toggle_button(ui, perf_style, "Perf", pal, true)
                            .on_hover_text("Toggle live pipeline performance and resource metrics")
                            .clicked()
                        {
                            self.show_perf_metrics = !self.show_perf_metrics;
                        }
                    });
                });
            } else {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.spacing_mut().item_spacing.y = 4.0;
                    audio_and_link(self, ui);
                    if toggle_button(ui, perf_style, "Perf", pal, true)
                        .on_hover_text("Toggle live pipeline performance and resource metrics")
                        .clicked()
                    {
                        self.show_perf_metrics = !self.show_perf_metrics;
                    }
                });
            }

            ui.separator();
            render_telemetry_footer(
                ui,
                pal,
                self.settings.audio_enabled,
                self.settings.audio_muted,
                self.settings.ios_audio_routing,
                is_ios,
                session_snap,
            );

            if self.show_perf_metrics {
                self.render_perf_metrics_strip(ui, pal, session_snap);
            }
        });
    }

    fn render_perf_metrics_strip(
        &mut self,
        ui: &mut egui::Ui,
        pal: &Palette,
        session_snap: &SessionSnapshot,
    ) {
        let totals = &session_snap.metrics.totals;
        let rates = &session_snap.metrics.rates;

        panel_card_frame(pal, pal.border, 1.0, 8).show(ui, |ui| {
            ui.set_max_width(ui.available_width());
            let video_line = format!(
                "Video: Rx {:.1} | Dec {:.1} | Ren {:.1} fps | Drop {:.1}% (stale {}, bp {}) | Dec {:.2} ms | Pacing {:.1} ms | Pool {:.0}% ({}/{}) | Err {} | HW->SW {} | GL reset {}",
                rates.received_fps,
                rates.decoded_fps,
                rates.rendered_fps,
                rates.frame_drop_pct,
                totals.video_frames_dropped_stale,
                totals.video_packets_dropped_backpressure,
                rates.decoder_processing_ms,
                rates.present_interval_ms,
                rates.pool_reuse_pct,
                totals.pool_reuses,
                totals.pool_reuses + totals.pool_allocations,
                totals.video_decoder_errors,
                totals.video_hw_fallbacks,
                totals.video_gl_resets,
            );
            ui.add(
                egui::Label::new(
                    egui::RichText::new(video_line)
                        .size(11.0)
                        .color(pal.text_secondary),
                )
                .wrap(),
            );

            if self.settings.audio_enabled {
                let codec_name = if self.session.is_ios() {
                    "AAC-ELD"
                } else {
                    "Opus"
                };
                let audio_line = format!(
                    "Audio: {:.1} ms est. latency | {}% ringbuf | Underruns {} | Overflows {} | Trimmed {} | {} dec {:.2} ms",
                    rates.audio_latency_ms,
                    totals.audio_occupancy_pct,
                    totals.audio_underruns,
                    totals.audio_overflows,
                    totals.audio_trimmed_frames,
                    codec_name,
                    rates.audio_decode_ms,
                );
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(audio_line)
                            .size(11.0)
                            .color(pal.text_secondary),
                    )
                    .wrap(),
                );
            }

            let sys_line = format!(
                "System: CPU {:.1}% | RAM {:.0} MB (priv {:.0} MB) | Threads {}",
                rates.cpu_percent,
                rates.ram_working_mb,
                rates.ram_private_mb,
                totals.sys_thread_count,
            );
            if ui.available_width() >= 640.0 {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(&sys_line)
                            .size(11.0)
                            .color(pal.text_primary),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if action_cursor(ui.small_button("Save Snapshot"), true)
                            .on_hover_text("Save anonymized offline JSON snapshot to AppData")
                            .clicked()
                        {
                            self.export_current_benchmark(session_snap);
                        }
                    });
                });
            } else {
                ui.vertical(|ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&sys_line)
                                .size(11.0)
                                .color(pal.text_primary),
                        )
                        .wrap(),
                    );
                    if action_cursor(ui.small_button("Save Snapshot"), true)
                        .on_hover_text("Save anonymized offline JSON snapshot to AppData")
                        .clicked()
                    {
                        self.export_current_benchmark(session_snap);
                    }
                });
            }
            if let Some((ok, ref msg)) = self.benchmark_feedback {
                let col = if ok { pal.status_ok } else { pal.status_warn };
                ui.add(egui::Label::new(egui::RichText::new(msg).size(11.0).color(col)).wrap());
            }
        });
    }
}

#[derive(Clone, Copy)]
enum ToggleStyle {
    Inactive,
    Accent,
    Warn,
}

fn toggle_button(
    ui: &mut egui::Ui,
    style: ToggleStyle,
    label: &str,
    pal: &Palette,
    enabled: bool,
) -> egui::Response {
    let (fill, stroke_color, stroke_w, text_color) = match style {
        ToggleStyle::Inactive => (pal.card, pal.border, 1.0, pal.text_primary),
        ToggleStyle::Accent => (pal.accent, pal.accent_focus, 1.0, pal.accent_text),
        ToggleStyle::Warn => (pal.card, pal.status_warn, 1.5, pal.status_warn),
    };
    let btn = egui::Button::new(egui::RichText::new(label).color(text_color))
        .fill(fill)
        .stroke(egui::Stroke::new(stroke_w, stroke_color));
    action_cursor(ui.add_enabled(enabled, btn), enabled)
}

fn render_telemetry_footer(
    ui: &mut egui::Ui,
    pal: &Palette,
    audio_enabled: bool,
    audio_muted: bool,
    ios_routing: crate::state::IosAudioRouting,
    is_ios: bool,
    session_snap: &SessionSnapshot,
) {
    let audio_status = if !audio_enabled {
        Some((pal.text_secondary, "Audio off".to_string()))
    } else if let Some(ref note) = session_snap.metrics.audio_note {
        let col = if note == "Audio: iPhone saja" {
            pal.text_secondary
        } else {
            pal.status_warn
        };
        Some((col, note.clone()))
    } else if session_snap.metrics.audio_active {
        if audio_muted {
            Some((pal.text_secondary, "Audio muted".to_string()))
        } else {
            let audio_tag = if is_ios && ios_routing.mutes_phone_speaker() {
                "Audio: PC saja"
            } else if !is_ios && session_snap.metrics.multi_link_active {
                "Audio live (Wi-Fi)"
            } else {
                "Audio live"
            };
            Some((pal.status_ok, audio_tag.to_string()))
        }
    } else {
        None
    };

    let telemetry = if session_snap.metrics.video_width > 0 {
        let codec_short = if session_snap.metrics.video_codec_label.contains("265") {
            "H.265"
        } else {
            "H.264"
        };
        let link_label = if session_snap.metrics.multi_link_active {
            "USB Video + Wi-Fi Audio"
        } else {
            session_snap.metrics.transport_type.label()
        };
        let bitrate_suffix = if session_snap.metrics.video_bitrate_mbps > 0.0 {
            format!(" | {:.2} Mbps", session_snap.metrics.video_bitrate_mbps)
        } else {
            String::new()
        };
        format!(
            "{}x{} | {:.1} FPS | {:.1} ms | {} | {} | {}{}",
            session_snap.metrics.video_width,
            session_snap.metrics.video_height,
            session_snap.metrics.fps,
            session_snap.metrics.decode_latency_ms,
            codec_short,
            session_snap.metrics.decoder_backend,
            link_label,
            bitrate_suffix,
        )
    } else {
        "Waiting for stream telemetry".into()
    };

    // Keep telemetry on its own dedicated bottom row so FPS/codec never overlap buttons.
    let avail_w = ui.available_width();
    let short_audio = audio_status.as_ref().is_none_or(|(_, s)| s.len() <= 32);
    if avail_w >= 820.0 && short_audio {
        ui.horizontal(|ui| {
            if let Some((col, msg)) = &audio_status {
                ui.label(egui::RichText::new(msg).size(11.5).color(*col));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(&telemetry)
                        .size(12.0)
                        .color(pal.text_secondary),
                );
            });
        });
    } else {
        ui.vertical(|ui| {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(&telemetry)
                        .size(12.0)
                        .color(pal.text_secondary),
                )
                .wrap(),
            );
            if let Some((col, msg)) = &audio_status {
                ui.add(egui::Label::new(egui::RichText::new(msg).size(11.5).color(*col)).wrap());
            }
        });
    }
}
