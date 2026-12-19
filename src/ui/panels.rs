//! 各パネルの描画。パネルの順序と表示中の操作は App::update から呼び出す。
use super::{App, Color32, RecorderPhase, Result, RichText, egui};

impl App {
    pub(super) fn show_actions(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("actions").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("TalkRecorder").strong().size(20.));
                if self.recorder.is_none() {
                    if ui
                        .add_enabled(
                            self.can_edit_settings(),
                            egui::Button::new(self.stop_after_secs.map_or_else(
                                || "録音開始".to_owned(),
                                |limit| format!("録音開始（{limit:.0}秒）"),
                            )),
                        )
                        .clicked()
                    {
                        self.recording_requested = true;
                    }
                } else if let Some(r) = &self.recorder
                    && ui
                        .add_enabled(
                            r.phase_reader()() != RecorderPhase::Finalizing,
                            egui::Button::new("停止"),
                        )
                        .clicked()
                {
                    r.stop();
                }
                if ui
                    .add_enabled(self.can_edit_settings(), egui::Button::new("設定を保存"))
                    .clicked()
                {
                    self.message = match self.config.save_atomic(&self.path) {
                        Ok(()) => {
                            self.device_settings.mark_saved(&self.config);
                            self.device_save_error = None;
                            "設定を保存しました".into()
                        }
                        Err(e) => format!("{e:#}"),
                    };
                }
                if ui
                    .add_enabled(
                        !self.exit && self.tray.is_some(),
                        egui::Button::new("トレイへ"),
                    )
                    .clicked()
                {
                    self.hidden = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                }
                if ui
                    .add_enabled(!self.exit, egui::Button::new("終了"))
                    .clicked()
                {
                    self.request_exit();
                }
                if self
                    .recorder
                    .as_ref()
                    .is_some_and(|r| r.phase_reader()() == RecorderPhase::Recording)
                {
                    ui.label(
                        RichText::new("● 録音中")
                            .strong()
                            .color(if ui.visuals().dark_mode {
                                Color32::LIGHT_RED
                            } else {
                                Color32::from_rgb(163, 27, 45)
                            }),
                    );
                } else if self.recording_requested {
                    ui.label("録音準備中");
                }
            });
            ui.horizontal(|ui| {
                for (index, label) in ["デバイス", "保存・時間", "音声処理", "録音ログ", "録音一覧"]
                    .iter()
                    .enumerate()
                {
                    ui.selectable_value(&mut self.page, index, *label);
                }
            });
            if self.mic_reference_test
                && let Some(recorder) = &self.recorder
            {
                let seconds = recorder.status().elapsed_secs;
                let prompt = if seconds < 10.0 {
                    "静かにお待ちください（10秒から発話）"
                } else if seconds < 20.0 {
                    "話してください（1回目）"
                } else if seconds < 45.0 {
                    "静かにお待ちください"
                } else if seconds < 55.0 {
                    "話してください（2回目）"
                } else if seconds < 74.0 {
                    "静かにお待ちください（74秒で自動停止）"
                } else {
                    "録音を確定しています"
                };
                ui.label(RichText::new(prompt).strong().size(22.0));
            }
        });
    }
    pub(super) fn show_status(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            if let Some(r) = &self.recorder {
                let s = r.status();
                ui.label(&s.message);
                if let Some(warning) = s.audit_warning() {
                    ui.label(warning);
                }
                ui.label(format!(
                    "{} {:.1} 秒　編集後 {:.1} 秒　解析待ち {:.1} 秒",
                    if s.phase == RecorderPhase::Preview {
                        "入力確認"
                    } else {
                        "録音"
                    },
                    s.elapsed_secs,
                    s.saved_secs,
                    s.pending_secs
                ));
                if let Some(path) = &s.folder {
                    let progress = s.save_progress();
                    ui.horizontal_wrapped(|ui| {
                        if let Some(active) = progress.active {
                            let stage = match active.parts {
                                None => "保存準備中".into(),
                                Some((done, total)) if done < total => {
                                    format!("書き出し中（内部ファイル {done}/{total}）")
                                }
                                Some(_) => "ファイル確定・検証中".into(),
                            };
                            ui.label(format!("区間 {:06} {stage}", active.number));
                        }
                        ui.label(format!("保存待ち {} 区間", progress.queued));
                        ui.label(format!("保存済み {} 区間", progress.saved));
                        if progress.skipped > 0 {
                            ui.label(format!("除外 {} 区間", progress.skipped));
                        }
                        if progress.failed > 0 {
                            ui.label(format!("保存失敗 {} 区間", progress.failed));
                        }
                    });
                    ui.label(path.display().to_string());
                }
            } else {
                if self.recovery.is_some() {
                    ui.label("未完了録音を確認中");
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label(if self.message.is_empty() {
                        if self.recovery.is_some() {
                            ""
                        } else {
                            "停止中"
                        }
                    } else {
                        &self.message
                    });
                    if self.recordings_view.has_recent() && ui.button("今回の録音を確認").clicked()
                    {
                        self.recordings_view.select_recent(true);
                        self.page = 4;
                    }
                });
            }
            if let Some(error) = &self.device_save_error {
                ui.colored_label(Color32::YELLOW, error);
            }
        });
    }
    pub(super) fn show_page(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default().show(ctx, |ui| {
            if self.page == 4 {
                self.recordings_view
                    .show(ui, &self.config.output_dir, &self.config.ffmpeg_path);
                return;
            }
            if self.page == 3 {
                self.audit_view.show(ui, &self.config.output_dir);
                return;
            }
            egui::ScrollArea::vertical().show(ui, |ui| match self.page {
                0 => self.devices(ui),
                1 => {
                    ui.add_enabled_ui(self.can_edit_settings(), |ui| self.settings(ui));
                }
                _ => {
                    ui.add_enabled_ui(self.can_edit_settings(), |ui| self.speech_settings(ui));
                }
            });
        });
    }
    pub(super) fn show_folder_picker(&mut self, ctx: &egui::Context) {
        if let Some(current) = self.folder_picker.clone() {
            let mut open = true;
            let mut chosen = false;
            egui::Window::new("保存先を選択")
                .open(&mut open)
                .collapsible(false)
                .show(ctx, |ui| {
                    ui.label(current.display().to_string());
                    ui.horizontal(|ui| {
                        if ui.button("上へ").clicked()
                            && let Some(p) = current.parent()
                        {
                            self.folder_picker = Some(p.into());
                        }
                        if ui.button("このフォルダーを選択").clicked() {
                            self.config.output_dir = current.clone();
                            chosen = true;
                        }
                    });
                    egui::ScrollArea::vertical()
                        .max_height(350.)
                        .show(ui, |ui| {
                            if let Ok(entries) = std::fs::read_dir(&current) {
                                for entry in entries.filter_map(Result::ok) {
                                    if entry.file_type().is_ok_and(|t| t.is_dir())
                                        && ui.button(entry.file_name().to_string_lossy()).clicked()
                                    {
                                        self.folder_picker = Some(entry.path());
                                    }
                                }
                            }
                        });
                });
            if !open || chosen {
                self.folder_picker = None;
            }
        }
    }
}
