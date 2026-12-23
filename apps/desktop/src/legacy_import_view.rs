//! The interactive, read-only preview and selection for a Stamina import.

use crate::localization;
use eframe::egui;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct ImportItem {
    pub label: String,
    pub details: String,
    pub selected: bool,
}

#[derive(Clone, Debug)]
pub struct MediaItem {
    pub kind: crate::legacy_media::MediaKind,
    pub item: ImportItem,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    Windows1251,
    Utf8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conflict {
    Skip,
    Copy,
}

#[derive(Debug)]
pub struct ImportView {
    pub open: bool,
    pub directory: Option<PathBuf>,
    pub encoding: Option<Encoding>,
    pub conflict: Conflict,
    pub files: Vec<ImportItem>,
    pub profiles: Vec<ImportItem>,
    pub media: Vec<MediaItem>,
    pub notices: Vec<String>,
    pub error: String,
    pub result: String,
    pub inspected: bool,
    pub loading: bool,
    pub committing: bool,
}

impl Default for ImportView {
    fn default() -> Self {
        Self {
            open: false,
            directory: None,
            encoding: None,
            conflict: Conflict::Skip,
            files: Vec::new(),
            profiles: Vec::new(),
            media: Vec::new(),
            notices: Vec::new(),
            error: String::new(),
            result: String::new(),
            inspected: false,
            loading: false,
            committing: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    None,
    ChooseDirectory,
    Inspect,
    Import,
}

impl ImportView {
    /// Drop the preview whenever its source or decoding choice changes.
    pub fn clear_preview(&mut self) {
        self.inspected = false;
        self.loading = false;
        self.files.clear();
        self.profiles.clear();
        self.media.clear();
        self.notices.clear();
        self.error.clear();
        self.result.clear();
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Action {
        let mut open = self.open;
        let mut action = Action::None;
        egui::Window::new(localization::tr("stamina_import.title"))
            .open(&mut open)
            .default_width(620.0)
            .default_height(500.0)
            .resizable(true)
            .show(ctx, |ui| {
                crate::ui_style::apply(ui);
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.label(localization::tr("stamina_import.explanation"));
                    ui.add_enabled_ui(!self.committing, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .button(localization::tr("stamina_import.choose"))
                                .clicked()
                            {
                                action = Action::ChooseDirectory;
                            }
                            if let Some(path) = &self.directory {
                                ui.label(path.display().to_string());
                            } else {
                                ui.label(localization::tr("stamina_import.no_directory"));
                            }
                        })
                    });
                    ui.add_enabled_ui(!self.committing, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(localization::tr("stamina_import.encoding"));
                            let changed = ui
                                .radio_value(
                                    &mut self.encoding,
                                    Some(Encoding::Windows1251),
                                    "Windows-1251",
                                )
                                .changed()
                                | ui.radio_value(&mut self.encoding, Some(Encoding::Utf8), "UTF-8")
                                    .changed();
                            if changed {
                                self.clear_preview();
                            }
                        })
                    });
                    if self.encoding.is_none() {
                        ui.label(localization::tr("stamina_media.encoding_note"));
                    }
                    if ui
                        .add_enabled(
                            self.directory.is_some() && !self.loading,
                            egui::Button::new(localization::tr("stamina_import.inspect")),
                        )
                        .clicked()
                    {
                        action = Action::Inspect;
                    }
                    if self.loading {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(localization::tr("stamina_media.loading"));
                        });
                        if self.committing {
                            ui.label(localization::tr("stamina_media.cancel_note"));
                        }
                    }
                    if !self.error.is_empty() {
                        ui.colored_label(ui.visuals().error_fg_color, &self.error);
                    }
                    if !self.result.is_empty() {
                        ui.label(&self.result);
                    }
                    if !self.inspected {
                        return;
                    }
                    ui.separator();
                    ui.heading(localization::tr("stamina_import.files"));
                    ui.label(localization::tr("stamina_import.phrases_note"));
                    if self.files.is_empty() {
                        ui.label(localization::tr("stamina_import.none"));
                    }
                    for item in &mut self.files {
                        ui.checkbox(&mut item.selected, &item.label);
                        if !item.details.is_empty() {
                            ui.label(&item.details);
                        }
                    }
                    ui.heading(localization::tr("stamina_import.profiles"));
                    if self.profiles.is_empty() {
                        ui.label(localization::tr("stamina_import.none"));
                    }
                    for item in &mut self.profiles {
                        ui.checkbox(&mut item.selected, &item.label);
                        if !item.details.is_empty() {
                            ui.label(&item.details);
                        }
                    }
                    ui.heading(localization::tr("stamina_media.heading"));
                    ui.label(localization::tr("stamina_media.sound_note"));
                    ui.label(localization::tr("stamina_media.behavior_note"));
                    if self.media.is_empty() {
                        ui.label(localization::tr("stamina_import.none"));
                    }
                    for (kind, label) in [
                        (crate::legacy_media::MediaKind::Music, "stamina_media.music"),
                        (
                            crate::legacy_media::MediaKind::ErrorSound,
                            "stamina_media.error_sound",
                        ),
                        (
                            crate::legacy_media::MediaKind::StartSound,
                            "stamina_media.start_sound",
                        ),
                        (
                            crate::legacy_media::MediaKind::GoodSound,
                            "stamina_media.good_sound",
                        ),
                        (
                            crate::legacy_media::MediaKind::BadSound,
                            "stamina_media.bad_sound",
                        ),
                        (
                            crate::legacy_media::MediaKind::LaughSound,
                            "stamina_media.laugh_sound",
                        ),
                        (
                            crate::legacy_media::MediaKind::HelloSound,
                            "stamina_media.hello_sound",
                        ),
                        (
                            crate::legacy_media::MediaKind::ByeSound,
                            "stamina_media.bye_sound",
                        ),
                        (
                            crate::legacy_media::MediaKind::Background,
                            "stamina_media.background",
                        ),
                    ] {
                        if !self.media.iter().any(|entry| entry.kind == kind) {
                            continue;
                        }
                        ui.push_id(label, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.strong(localization::tr(label));
                                if ui
                                    .button(format!(
                                        "{}: {}",
                                        localization::tr("stamina_media.select_all"),
                                        localization::tr(label)
                                    ))
                                    .clicked()
                                {
                                    for entry in
                                        self.media.iter_mut().filter(|entry| entry.kind == kind)
                                    {
                                        entry.item.selected = true;
                                    }
                                }
                                if ui
                                    .button(format!(
                                        "{}: {}",
                                        localization::tr("stamina_media.select_none"),
                                        localization::tr(label)
                                    ))
                                    .clicked()
                                {
                                    for entry in
                                        self.media.iter_mut().filter(|entry| entry.kind == kind)
                                    {
                                        entry.item.selected = false;
                                    }
                                }
                            });
                            for entry in self.media.iter_mut().filter(|entry| entry.kind == kind) {
                                ui.checkbox(&mut entry.item.selected, &entry.item.label);
                                if !entry.item.details.is_empty() {
                                    ui.label(&entry.item.details);
                                }
                            }
                        });
                    }
                    if !self.notices.is_empty() {
                        ui.heading(localization::tr("stamina_import.notices"));
                        for notice in &self.notices {
                            ui.label(notice);
                        }
                    }
                    ui.separator();
                    ui.label(localization::tr("stamina_import.conflicts"));
                    ui.horizontal_wrapped(|ui| {
                        ui.radio_value(
                            &mut self.conflict,
                            Conflict::Skip,
                            localization::tr("stamina_import.skip"),
                        );
                        ui.radio_value(
                            &mut self.conflict,
                            Conflict::Copy,
                            localization::tr("stamina_import.copy"),
                        );
                    });
                    let selected = !self.loading
                        && (self
                            .files
                            .iter()
                            .chain(&self.profiles)
                            .any(|item| item.selected)
                            || self.media.iter().any(|entry| entry.item.selected));
                    if ui
                        .add_enabled(
                            selected,
                            egui::Button::new(localization::tr("stamina_import.import")),
                        )
                        .clicked()
                    {
                        action = Action::Import;
                    }
                });
            });
        self.open = open;
        action
    }
}

/// A scan may update the view only while it still matches the visible request.
pub fn scan_result_is_current(
    window_open: bool,
    scan_generation: u64,
    current_generation: u64,
    scan_path: &std::path::Path,
    current_path: Option<&std::path::Path>,
    scan_encoding: Option<Encoding>,
    current_encoding: Option<Encoding>,
) -> bool {
    window_open
        && scan_generation == current_generation
        && current_path == Some(scan_path)
        && scan_encoding == current_encoding
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn accepts_matching_media_preview_request() {
        let path = PathBuf::from("legacy");
        assert!(scan_result_is_current(
            true,
            7,
            7,
            &path,
            Some(&path),
            None,
            None
        ));
    }

    #[test]
    fn ignores_closed_and_stale_media_preview_requests() {
        let path = PathBuf::from("legacy");
        assert!(!scan_result_is_current(
            false,
            7,
            7,
            &path,
            Some(&path),
            None,
            None
        ));
        assert!(!scan_result_is_current(
            true,
            7,
            8,
            &path,
            Some(&path),
            None,
            None
        ));
        assert!(!scan_result_is_current(
            true,
            7,
            7,
            &path,
            Some(Path::new("other")),
            None,
            None
        ));
        assert!(!scan_result_is_current(
            true,
            7,
            7,
            &path,
            Some(&path),
            Some(Encoding::Utf8),
            Some(Encoding::Windows1251)
        ));
    }
}
