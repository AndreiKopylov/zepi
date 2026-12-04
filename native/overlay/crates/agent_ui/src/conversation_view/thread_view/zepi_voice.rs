use std::{path::PathBuf, time::Duration};

use audio::zepi_voice::{self, Availability, Config, Recording};

use super::*;

#[derive(Default)]
pub(super) struct VoiceState {
    recording: Option<(Recording, PathBuf, Config)>,
    limit: Option<Task<()>>,
    blur: Option<Subscription>,
    running: bool,
    notice: Option<(String, Color)>,
}

impl ThreadView {
    pub(super) fn render_voice_input(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.agent_id.as_ref() != "zepi-pi" || !Availability::get(cx) {
            return None;
        }
        let voice = &self.zepi_voice;
        let recording = voice.recording.is_some();
        let read_only = self.message_editor.read(cx).editor().read(cx).read_only(cx);
        let (icon, label, color) = if recording {
            (
                IconName::Mic,
                "Stop and transcribe · Esc to cancel",
                Color::Error,
            )
        } else if voice.running {
            (IconName::LoadCircle, "Transcribing…", Color::Muted)
        } else if let Some((notice, _)) = &voice.notice {
            (IconName::Mic, notice.as_str(), Color::Default)
        } else {
            (IconName::Mic, "Dictate into this draft", Color::Default)
        };
        let label = label.to_owned();
        let button = IconButton::new("zepi-dictate", icon)
            .icon_color(color)
            .toggle_state(recording)
            .selected_style(ButtonStyle::Tinted(TintColor::Error))
            .selected_icon_color(Color::Error)
            .aria_label(label.clone())
            .tooltip(Tooltip::text(label))
            .disabled(voice.running || (read_only && !recording))
            .on_click(cx.listener(move |view, _, window, cx| {
                view.set_voice_recording(!recording, window, cx)
            }));
        let button = if matches!(voice.notice, Some((_, Color::Error))) {
            button.indicator(Indicator::dot().color(Color::Error))
        } else {
            button
        };
        Some(button.into_any_element())
    }

    pub(super) fn cancel_voice_input(&mut self, cx: &mut Context<Self>) {
        if self.zepi_voice.recording.take().is_some() {
            self.zepi_voice.limit.take();
            self.zepi_voice.blur.take();
            cx.notify();
        }
    }

    pub(super) fn cancel_voice_action(
        &mut self,
        _: &menu::Cancel,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.zepi_voice.recording.is_some() {
            self.cancel_voice_input(cx);
        } else {
            cx.propagate();
        }
    }

    fn set_voice_recording(&mut self, enabled: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.zepi_voice.running || enabled == self.zepi_voice.recording.is_some() {
            return;
        }
        self.zepi_voice.notice = None;
        if let Some((recording, root, config)) = self.zepi_voice.recording.take() {
            self.zepi_voice.limit.take();
            self.zepi_voice.blur.take();
            self.zepi_voice.running = true;
            let task = cx.background_spawn(async move {
                zepi_voice::transcribe(&root, config, recording.stop()?)
            });
            cx.spawn_in(window, async move |view, cx| {
                let result = task.await;
                let _ = view.update_in(cx, |view, window, cx| {
                    view.zepi_voice.running = false;
                    cx.notify();
                    if !Availability::get(cx) {
                        return;
                    }
                    match result {
                        Ok(text) if text.is_empty() => {
                            view.voice_notice("No speech detected", Color::Muted, cx)
                        }
                        Ok(text) => {
                            let editor = view.message_editor.read(cx);
                            if !editor.editor().read(cx).read_only(cx) {
                                let end = editor.text(cx).len();
                                let text = if end > 0 { format!("\n{text}") } else { text };
                                view.message_editor.update(cx, |editor, cx| {
                                    editor.set_cursor_offset(end, window, cx);
                                    editor.insert_text(&text, window, cx);
                                });
                            }
                        }
                        Err(error) => view.voice_notice(&error.to_string(), Color::Error, cx),
                    }
                });
            })
            .detach();
        } else {
            let Some(root) = zepi_voice::directory() else {
                return;
            };
            let config = zepi_voice::config(&root);
            if !config.available(&root) {
                Availability::refresh(&root, &config, cx);
                return;
            }
            let device = audio::AudioSettings::get_global(cx)
                .input_audio_device
                .as_ref();
            match Recording::start(device) {
                Ok(recording) => {
                    self.zepi_voice.recording = Some((recording, root, config));
                    let focus = self.message_editor.focus_handle(cx);
                    window.focus(&focus, cx);
                    self.zepi_voice.blur =
                        Some(
                            cx.on_focus_out(&self.focus_handle, window, |view, _, _, cx| {
                                view.cancel_voice_input(cx);
                            }),
                        );
                    self.zepi_voice.limit = Some(cx.spawn_in(window, async move |view, cx| {
                        cx.background_executor()
                            .timer(Duration::from_secs(zepi_voice::MAX_SECONDS.into()))
                            .await;
                        let _ = view.update_in(cx, |view, window, cx| {
                            view.set_voice_recording(false, window, cx);
                        });
                    }));
                }
                Err(error) => self.voice_notice(&error.to_string(), Color::Error, cx),
            }
        }
        cx.notify();
    }

    fn voice_notice(&mut self, text: &str, color: Color, cx: &mut Context<Self>) {
        self.zepi_voice.notice = Some((text.to_owned(), color));
        cx.notify();
    }
}
