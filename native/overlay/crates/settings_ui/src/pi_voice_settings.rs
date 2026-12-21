use std::path::PathBuf;

use audio::zepi_voice::{self, Availability, Backend, Config, EngineUpdate, Language};
use gpui::{Context, IntoElement, PathPromptOptions, Render, Window};
use ui::{ContextMenu, DropdownMenu, DropdownStyle, IconPosition, Switch, ToggleState, prelude::*};

pub(crate) struct PiVoiceSettingsView {
    root: PathBuf,
    config: Config,
    busy: bool,
    error: Option<String>,
    checking_update: bool,
    update_status: Option<Result<Option<EngineUpdate>, String>>,
}

impl PiVoiceSettingsView {
    pub(crate) fn new(root: PathBuf) -> Self {
        let config = zepi_voice::config(&root);
        Self {
            root,
            config,
            busy: false,
            error: None,
            checking_update: false,
            update_status: None,
        }
    }

    fn save(&mut self, config: Config, cx: &mut Context<Self>) {
        match zepi_voice::save_config(&self.root, &config) {
            Ok(()) => {
                Availability::refresh(&self.root, &config, cx);
                if self.config.install_dir != config.install_dir {
                    self.update_status = None;
                }
                self.config = config;
                self.error = None;
            }
            Err(error) => self.error = Some(format!("Could not save voice settings: {error}")),
        }
        cx.notify();
    }

    fn choose_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose a folder for the voice engine and models".into()),
        });
        cx.spawn_in(window, async move |view, cx| {
            let Ok(Ok(Some(mut paths))) = prompt.await else {
                return;
            };
            let Some(path) = paths.pop().filter(|path| path.is_absolute()) else {
                return;
            };
            let _ = view.update_in(cx, |view, _, cx| {
                if !view.busy {
                    view.save(
                        Config {
                            install_dir: Some(path),
                            ..view.config.clone()
                        },
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn choice<T: Copy + Eq + 'static>(
        &self,
        id: &'static str,
        choices: &'static [(&'static str, T)],
        selected: T,
        update: fn(&mut Config, T),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DropdownMenu {
        let label = choices
            .iter()
            .find(|(_, value)| *value == selected)
            .map(|(name, _)| *name)
            .unwrap_or("Select");
        let view = cx.weak_entity();
        let menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
            for &(label, value) in choices {
                let view = view.clone();
                menu = menu.toggleable_entry(
                    label,
                    value == selected,
                    IconPosition::End,
                    None,
                    move |_, cx| {
                        let _ = view.update(cx, |view, cx| {
                            if !view.busy {
                                let mut config = view.config.clone();
                                update(&mut config, value);
                                view.save(config, cx);
                            }
                        });
                    },
                );
            }
            menu
        });
        DropdownMenu::new(id, label, menu)
            .style(DropdownStyle::Outlined)
            .disabled(self.busy)
    }

    fn install(&mut self, update: Option<EngineUpdate>, cx: &mut Context<Self>) {
        if self.busy || self.checking_update {
            return;
        }
        self.busy = true;
        self.error = None;
        self.update_status = None;
        let settings_dir = self.root.clone();
        let root = self.config.install_dir(&settings_dir);
        let updating = update.is_some();
        let install = cx.background_spawn(async move {
            if let Some(update) = update {
                zepi_voice::update(&root, &update).await
            } else {
                zepi_voice::install(&root).await
            }
        });
        cx.spawn(async move |view, cx| {
            let result = install.await;
            cx.update(|cx| {
                Availability::refresh(&settings_dir, &zepi_voice::config(&settings_dir), cx);
                let _ = view.update(cx, |view, cx| {
                    view.busy = false;
                    match result {
                        Ok(()) => view.update_status = None,
                        Err(error) => {
                            let action = if updating { "Update" } else { "Installation" };
                            view.error = Some(format!("{action} failed: {error:#}"));
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    fn check_update(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.checking_update {
            return;
        }
        let Some(version) = zepi_voice::installed_version(&self.config.install_dir(&self.root))
        else {
            return;
        };
        self.checking_update = true;
        self.update_status = None;
        let check = cx.background_spawn(async move { zepi_voice::check_update(&version) });
        cx.spawn(async move |view, cx| {
            let result = check.await;
            let _ = view.update(cx, |view, cx| {
                view.checking_update = false;
                view.update_status =
                    Some(result.map_err(|error| format!("Update check failed: {error:#}")));
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

impl Render for PiVoiceSettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let folder = self.config.install_dir(&self.root);
        let missing = zepi_voice::missing_files(&folder);
        let repair = !missing.is_empty();
        let version = if repair { None } else { zepi_voice::installed_version(&folder) };
        let installed = version.is_some();
        let update = self
            .update_status
            .as_ref()
            .and_then(|status| status.as_ref().ok())
            .and_then(Option::as_ref);
        v_flex().size_full().px_8().py_4().gap_4()
            .child(v_flex().gap_1()
                .child(h_flex().gap_2()
                    .child(Label::new("Voice input"))
                    .child(Switch::new("voice-enabled", self.config.enabled.into())
                        .tab_index(0isize)
                        .aria_label("Enable voice input")
                        .on_click(cx.listener(|view, state, _, cx| {
                            view.save(Config { enabled: *state == ToggleState::Selected, ..view.config.clone() }, cx);
                        }))))
                .child(Label::new("Local dictation with whisper.cpp and Whisper Turbo Q5. Only text is inserted into your draft; nothing is sent automatically.").size(LabelSize::Small).color(Color::Muted))
                .child(div().min_h(px(16.)).flex_none().pt_1().child(Label::new(match &self.update_status {
                    _ if repair => "Installation incomplete".to_owned(),
                    Some(Ok(Some(update))) => format!("Update available: v{}.", update.version),
                    Some(Ok(None)) => "Already up to date.".to_owned(),
                    Some(Err(message)) => message.clone(),
                    None => "Voice settings save immediately; Check for update compares with the latest whisper.cpp release.".to_owned(),
                }).size(LabelSize::Small).color(match &self.update_status {
                    _ if repair => Color::Error,
                    Some(Err(_)) => Color::Error,
                    Some(_) => Color::Success,
                    None => Color::Muted,
                }))))
            .child(v_flex().gap_3().pt_4().border_t_1().border_color(cx.theme().colors().border_variant)
                .child(Label::new("Setup"))
                .child(Label::new(if let Some(version) = &version {
                    format!("Installed v{version} in {}.", folder.display())
                } else {
                    format!("Folder: {}", folder.display())
                }).size(LabelSize::Small).color(Color::Muted))
                .when(repair, |this| this
                    .child(Label::new("Missing files:").size(LabelSize::Small))
                    .children(missing.into_iter().map(|file| Label::new(file).size(LabelSize::Small).color(Color::Muted))))
                .child(h_flex().gap_2()
                    .when_else(installed, |this| this.child(Button::new("voice-check-update", "Check for update")
                        .style(ButtonStyle::Outlined).disabled(self.busy || self.checking_update)
                        .loading(self.checking_update)
                        .on_click(cx.listener(|view, _, _, cx| view.check_update(cx)))),
                        |this| this.child(Button::new("voice-install", if repair { "Repair installation" } else { "Download engines and model" })
                            .style(ButtonStyle::Filled).disabled(self.busy).loading(self.busy)
                            .aria_description("Downloads missing voice components")
                            .on_click(cx.listener(|view, _, _, cx| view.install(None, cx)))))
                    .child(Button::new("voice-choose-folder", if installed { "Change folder…" } else { "Choose folder…" })
                        .style(ButtonStyle::Outlined).disabled(self.busy || self.checking_update)
                        .on_click(cx.listener(|view, _, window, cx| view.choose_folder(window, cx))))
                    .when_some(update.cloned().filter(|_| installed), |this, update| this
                        .child(Button::new("voice-update", "Update Whisper").style(ButtonStyle::Filled)
                            .disabled(self.busy).loading(self.busy)
                            .on_click(cx.listener(move |view, _, _, cx| view.install(Some(update.clone()), cx))))))
                .when(!installed, |this| this.child(Label::new("CPU, NVIDIA CUDA and one shared model. About 1.3 GB on the first download; existing files are reused.")
                    .size(LabelSize::Small).color(Color::Muted)))
                .child(h_flex().gap_2().items_center()
                    .child(Label::new("Existing downloads stay in their original folder.").size(LabelSize::Small).color(Color::Muted))
                    .when(self.config.install_dir.is_some(), |this| this.child(Button::new("voice-default-folder", "Use default folder")
                        .style(ButtonStyle::Subtle).disabled(self.busy || self.checking_update)
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.save(Config { install_dir: None, ..view.config.clone() }, cx);
                        })))))
            )
            .child(v_flex().gap_2()
                .child(Label::new("Recognition engine"))
                .child(h_flex().child(self.choice("voice-backend", &[("CPU", Backend::Cpu), ("NVIDIA CUDA", Backend::Cuda)],
                    self.config.backend, |config, backend| config.backend = backend, window, cx)))
                .child(Label::new("CUDA requires an NVIDIA GPU and driver.").size(LabelSize::Small).color(Color::Muted)))
            .child(v_flex().gap_2()
                .child(Label::new("Language"))
                .child(h_flex().child(self.choice("voice-language", &[("Russian", Language::Ru), ("English", Language::En), ("Auto", Language::Auto)],
                    self.config.language, |config, language| config.language = language, window, cx)
                    .disabled(self.busy || !installed)))
                .child(Label::new("Choosing a language avoids a slow auto-detection pass on CPU.").size(LabelSize::Small).color(Color::Muted)))
            .when_some(self.error.clone(), |this, error| this.child(Label::new(error)
                .size(LabelSize::Small).color(Color::Error)))
    }
}

pub(crate) fn render_pi_voice_page(
    settings: &crate::SettingsWindow,
    _: &gpui::ScrollHandle,
    _: &mut Window,
    _: &mut Context<crate::SettingsWindow>,
) -> gpui::AnyElement {
    div()
        .size_full()
        .children(settings.pi_voice_settings.clone())
        .into_any_element()
}
