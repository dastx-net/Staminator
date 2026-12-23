mod background;
mod bundled_keyboards;
mod content;
mod content_editor;
mod external_text;
mod generated_modes;
mod hands;
#[path = "custom_keyboard_view.rs"]
mod keyboard;
mod keyboard_editor;
mod keyboard_manager;
mod keyboard_settings;
mod legacy_hash;
mod legacy_import;
mod legacy_import_view;
mod legacy_media;
mod lesson_generator;
mod localization;
mod progress_view;
mod result_view;
mod scaling;
mod storage_transfer;
mod training_view;
mod ui_style;
mod user_store;
mod window_geometry;
mod window_monitors;

use content::{ContentCatalog, ContentLanguage, Exercise};
use eframe::egui;
use result_view::ResultAction;
use staminator_core::{FormatArgs, Keystroke, Session, SessionState, StopReason};
use staminator_desktop::audio_resources::AudioResources;
use staminator_desktop::music::MusicService;
use staminator_desktop::sound::{self, SoundEvent};
use std::{
    collections::VecDeque,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Instant,
};
use user_store::UserStore;
use window_geometry::{LogicalRect, SavedWindowGeometry};

const MAIN_WINDOW: &str = "main";
const KEYBOARD_WINDOW: &str = "keyboard";
const HANDS_WINDOW: &str = "hands";

fn default_window_geometry(id: &str, visible: bool) -> SavedWindowGeometry {
    let rect = if id == MAIN_WINDOW {
        LogicalRect::new(80.0, 80.0, 1400.0, 560.0)
    } else if id == HANDS_WINDOW {
        LogicalRect::new(150.0, 200.0, 720.0, 400.0)
    } else {
        LogicalRect::new(120.0, 650.0, 1100.0, 420.0)
    };
    SavedWindowGeometry {
        rect,
        pixels_per_point: None,
        maximized: false,
        visible,
    }
}

struct WindowPlacementState {
    profile_id: String,
    main: SavedWindowGeometry,
    keyboard: SavedWindowGeometry,
    hands: SavedWindowGeometry,
    hands_builder: SavedWindowGeometry,
    hands_restore_pending: bool,
    keyboard_builder: SavedWindowGeometry,
    keyboard_builder_scale: f32,
    keyboard_restore_pending: bool,
    monitor_areas: Vec<LogicalRect>,
    monitor_scale: f32,
    last_monitor_check: Instant,
    dirty: bool,
    changed_at: Instant,
    // Allow native viewport commands to take effect before sampling geometry.
    settling_frames: u8,
}

fn sample_window(
    saved: &mut SavedWindowGeometry,
    info: &egui::ViewportInfo,
    size: egui::Vec2,
    zoom: f32,
) {
    if info.minimized == Some(true) {
        return;
    }
    if let Some(maximized) = info.maximized {
        saved.maximized = maximized;
    }
    if saved.maximized || info.fullscreen == Some(true) {
        return;
    }
    let mut rect = saved.rect;
    if let Some(outer) = info.outer_rect {
        rect.x = outer.min.x;
        rect.y = outer.min.y;
    }
    let size = info.inner_rect.map_or(size, |inner| inner.size());
    rect.width = size.x;
    rect.height = size.y;
    if window_geometry::is_valid_rect(rect) {
        saved.rect = rect;
        saved.pixels_per_point = info
            .native_pixels_per_point
            .map(|native| native * zoom)
            .filter(|scale| scale.is_finite() && *scale > 0.0 && *scale <= 16.0);
    }
}

fn rect_at_scale(saved: SavedWindowGeometry, current_scale: f32) -> LogicalRect {
    let mut rect = saved.rect;
    if let Some(scale) = saved
        .pixels_per_point
        .filter(|_| current_scale.is_finite() && current_scale > 0.0)
    {
        rect.x *= scale / current_scale;
        rect.y *= scale / current_scale;
    }
    rect
}

fn safe_window_rect(rect: LogicalRect, areas: &[LogicalRect]) -> LogicalRect {
    window_geometry::choose_visible_rect_on_monitors(Some(rect), rect, areas)
}

fn viewport_scale(ctx: &egui::Context, id: egui::ViewportId) -> Option<f32> {
    ctx.input(|input| {
        input
            .raw
            .viewports
            .get(&id)
            .and_then(|info| info.native_pixels_per_point)
    })
    .map(|scale| scale * ctx.zoom_factor())
    .filter(|scale| scale.is_finite() && *scale > 0.0)
}

fn areas_at_scale(areas: &[LogicalRect], source_scale: f32, target_scale: f32) -> Vec<LogicalRect> {
    let ratio = source_scale / target_scale;
    areas
        .iter()
        .map(|area| {
            LogicalRect::new(
                area.x * ratio,
                area.y * ratio,
                area.width * ratio,
                area.height * ratio,
            )
        })
        .collect()
}

fn apply_one_window(
    ctx: &egui::Context,
    id: egui::ViewportId,
    geometry: SavedWindowGeometry,
    scale: f32,
    areas: &[LogicalRect],
    can_position: bool,
) {
    let rect = safe_window_rect(rect_at_scale(geometry, scale), areas);
    ctx.send_viewport_cmd_to(id, egui::ViewportCommand::Maximized(false));
    ctx.send_viewport_cmd_to(
        id,
        egui::ViewportCommand::InnerSize(egui::vec2(rect.width, rect.height)),
    );
    if can_position {
        ctx.send_viewport_cmd_to(
            id,
            egui::ViewportCommand::OuterPosition(egui::pos2(rect.x, rect.y)),
        );
    }
    if geometry.maximized {
        ctx.send_viewport_cmd_to(id, egui::ViewportCommand::Maximized(true));
    }
}

fn background_mode(mode: user_store::BackgroundPlacement) -> &'static str {
    match mode {
        user_store::BackgroundPlacement::Fit => "fit",
        user_store::BackgroundPlacement::Fill => "fill",
        user_store::BackgroundPlacement::Tile => "tile",
    }
}

fn localized_error(key: &str, error: impl std::fmt::Display) -> String {
    localization::format(key, &FormatArgs::new().insert("error", error))
}

fn keyboard_setting_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .map(|path| path.join("Staminator").join("settings.txt"))
}

fn load_keyboard_setting_from(path: Option<&std::path::Path>) -> bool {
    path.and_then(|path| fs::read_to_string(path).ok())
        .is_none_or(|value| value.trim() != "false")
}

fn save_keyboard_setting_to(path: Option<&std::path::Path>, show: bool) {
    if let Some(path) = path
        && let Some(parent) = path.parent()
        && fs::create_dir_all(parent).is_ok()
    {
        let _ = fs::write(path, show.to_string());
    }
}

#[derive(Default)]
struct KeyboardInputQueue {
    events: Vec<egui::Event>,
    close_requested: bool,
    viewport: Option<(egui::ViewportInfo, egui::Vec2)>,
    scale_actions: Vec<scaling::ScaleAction>,
}

fn take_scale_actions(ctx: &egui::Context) -> Vec<scaling::ScaleAction> {
    ctx.input_mut(|input| {
        let mut actions = Vec::new();
        if input.viewport().focused == Some(false) {
            return actions;
        }
        let has_shortcut = input.events.iter().any(|event| {
            matches!(event, egui::Event::Key { .. }) && scaling::shortcut_action(event).is_some()
        });
        input.events.retain(|event| {
            if let Some(action) = scaling::shortcut_action(event) {
                actions.push(action);
                false
            } else {
                !(has_shortcut
                    && matches!(
                        event,
                        egui::Event::Text(_) | egui::Event::Ime(egui::ImeEvent::Commit(_))
                    ))
            }
        });
        if !actions.is_empty() {
            input.smooth_scroll_delta = egui::Vec2::ZERO;
        }
        actions
    })
}

fn scaled_content(ui: &mut egui::Ui, scale: f32, add: impl FnOnce(&mut egui::Ui)) {
    let size = ui.available_size().max(egui::vec2(1.0, 1.0)) * scale;
    egui::ScrollArea::both().show(ui, |ui| {
        ui.allocate_ui_with_layout(size, egui::Layout::top_down(egui::Align::Min), |ui| {
            ui.set_min_size(size);
            ui.set_max_size(size);
            add(ui);
        });
    });
}

fn queue_keyboard_input(
    queue: &Arc<Mutex<KeyboardInputQueue>>,
    ctx: &egui::Context,
    events: Vec<egui::Event>,
    close_requested: bool,
) {
    let events: Vec<_> = events
        .into_iter()
        .filter(|event| {
            matches!(
                event,
                egui::Event::Key { .. }
                    | egui::Event::Text(_)
                    | egui::Event::Ime(_)
                    | egui::Event::Copy
            )
        })
        .collect();
    if !events.is_empty() || close_requested {
        let mut pending = queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.events.extend(events);
        pending.close_requested |= close_requested;
        drop(pending);
        ctx.request_repaint_of(egui::ViewportId::ROOT);
    }
}

fn sync_catalog_with_database(
    catalog: &mut ContentCatalog,
    database: &mut stamina_data::storage::Database,
) -> Result<(), stamina_data::storage::StorageError> {
    if !catalog.stored_lessons().is_empty() && catalog.lesson_diagnostics().is_empty() {
        database.import_lessons_once(catalog.stored_lessons())?;
        let builtin = catalog
            .stored_lessons()
            .iter()
            .filter(|(_, built_in)| *built_in)
            .map(|(lesson, _)| lesson.clone())
            .collect::<Vec<_>>();
        if !builtin.is_empty() {
            database.sync_builtin_lessons(&builtin)?;
        }
    }
    let lessons = database.list_lessons()?;
    if lessons.is_empty() && !catalog.lesson_diagnostics().is_empty() {
        return Ok(());
    }
    let mut groups = std::collections::HashMap::new();
    for (lesson, built_in) in &lessons {
        let key = format!("lesson_group:{}", lesson.id);
        let source_group = catalog.lesson_groups().get(&lesson.id).cloned();
        let saved_group = database.get_app_setting(&key)?;
        let group = if *built_in && source_group.is_some() {
            if source_group != saved_group {
                database.set_app_setting(&key, source_group.as_deref().unwrap_or_default())?;
            }
            source_group
        } else {
            match saved_group {
                Some(group) => Some(group),
                None => {
                    if let Some(group) = &source_group {
                        database.set_app_setting(&key, group)?;
                    }
                    source_group
                }
            }
        };
        if let Some(group) = group {
            groups.insert(lesson.id.clone(), group);
        }
    }
    catalog.set_lesson_groups(groups);
    catalog.set_stored_lessons(lessons);
    Ok(())
}

fn append_next_phrase(
    session: &mut Session,
    phrases: &[Exercise],
    sequence: &mut generated_modes::PhraseSequence,
    index: &mut usize,
    ch: char,
    now: u64,
) -> Option<String> {
    if !matches!(
        session.snapshot(now).state,
        SessionState::Ready | SessionState::Running
    ) || session.remaining_chars() != 1
        || session.next_expected() != Some(ch)
    {
        return None;
    }
    let next = sequence.next()?;
    let text = phrases.get(next)?.text.clone();
    if session.append_expected(&text) {
        *index = next;
        Some(text)
    } else {
        None
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1400.0, 560.0])
            .with_min_inner_size([900.0, 320.0]),
        persist_window: false,
        ..Default::default()
    };
    eframe::run_native(
        "Staminator",
        options,
        Box::new(|cc| Ok(Box::new(StaminatorApp::new(cc)))),
    )
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum TrainingMode {
    #[default]
    Lessons,
    Phrases,
    Letters,
    AllKeys,
    ExternalText,
}

impl TrainingMode {
    const ALL: [Self; 5] = [
        Self::Lessons,
        Self::Phrases,
        Self::Letters,
        Self::AllKeys,
        Self::ExternalText,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::Lessons => "mode.lessons",
            Self::Phrases => "mode.phrases",
            Self::Letters => "mode.letters",
            Self::AllKeys => "mode.all-keys",
            Self::ExternalText => "mode.external",
        }
    }
}

type MediaScan = (
    u64,
    PathBuf,
    Option<legacy_import_view::Encoding>,
    Arc<std::sync::atomic::AtomicBool>,
    std::sync::mpsc::Receiver<std::io::Result<legacy_media::MediaPreview>>,
);

struct StaminatorApp {
    play_sound: fn(SoundEvent),
    sound_effects: Option<sound::SoundEffects>,
    goodbye_pending: Option<std::sync::mpsc::Receiver<()>>,
    goodbye_finished: bool,
    sound_profile_id: String,
    music: Option<MusicService>,
    music_profile_id: String,
    music_available: bool,
    selected_mode: TrainingMode,
    english_layout: bool,
    content_language: ContentLanguage,
    catalog: ContentCatalog,
    selected_content: [usize; 20],
    selected_lessons: [Option<String>; 10],
    chooser_open: bool,
    chooser_filter: String,
    chooser_preview: Option<usize>,
    lesson_editor: Option<content_editor::LessonEditor>,
    phrase_editor: Option<content_editor::PhraseEditor>,
    external_path: Option<PathBuf>,
    external_text: String,
    external_error: String,
    external_file_changed: bool,
    external_source: Option<external_text::ExternalFile>,
    external_reader: Option<external_text::ExternalTextStream<fs::File>>,
    external_positions: VecDeque<std::ops::Range<usize>>,
    external_start: usize,
    generation: u64,
    session: Option<Session>,
    session_text: String,
    phrase_sequence: Option<generated_modes::PhraseSequence>,
    started_at: Instant,
    last_result: Option<staminator_core::SessionStats>,
    show_keyboard: bool,
    keyboard_manager: keyboard_manager::KeyboardManager,
    show_hands: bool,
    hands_input: Arc<Mutex<KeyboardInputQueue>>,
    last_hands_state: Option<(keyboard::KeyboardLayout, Option<char>, bool, u32)>,
    window_placement: Option<WindowPlacementState>,
    keyboard_input: Arc<Mutex<KeyboardInputQueue>>,
    last_keyboard_state: Option<(keyboard::KeyboardLayout, Option<char>, u32)>,
    scale_profile_id: String,
    window_scales: [f32; 3],
    keyboard_setting_path: Option<PathBuf>,
    result_open: bool,
    result_completed: bool,
    result_title: String,
    result_recorded: bool,
    users: UserStore,
    profiles_open: bool,
    profile_management_open: bool,
    legacy_import_view: legacy_import_view::ImportView,
    legacy_import_preview: Option<legacy_import::Preview>,
    legacy_media_preview: Option<legacy_media::MediaPreview>,
    media_scan_generation: u64,
    media_scan: Option<MediaScan>,
    media_commit: Option<(
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::sync::mpsc::Receiver<legacy_media::BatchImportReport>,
    )>,
    profile_management_target: String,
    profile_delete_confirmation: Option<(String, String)>,
    progress_open: bool,
    profile_name_input: String,
    profile_error: String,
    lesson_transfer_error: String,
    background_open: bool,
    background_selection: Option<(bool, Option<PathBuf>)>,
    background_texture: Option<egui::TextureHandle>,
    background_error: String,
    background_files: Vec<PathBuf>,
    audio_open: bool,
    audio_counts: Option<(usize, usize)>,
    audio_error: String,
}

impl StaminatorApp {
    fn flush_window_placement(&mut self) -> bool {
        let Some(state) = self.window_placement.as_mut() else {
            return true;
        };
        if !state.dirty || state.profile_id != self.users.active_profile_id() {
            return !state.dirty;
        }
        for (id, value) in [
            (MAIN_WINDOW, state.main),
            (KEYBOARD_WINDOW, state.keyboard),
            (HANDS_WINDOW, state.hands),
        ] {
            if let Err(error) = self.users.set_window_geometry(id, Some(value)) {
                self.profile_error = localized_error("settings.save_error", error);
                return false;
            }
        }
        state.dirty = false;
        true
    }

    fn restore_window_placement(&mut self, ctx: &egui::Context, initial: bool) {
        let read = |id| self.users.window_geometry(id);
        let main = read(MAIN_WINDOW);
        let keyboard = read(KEYBOARD_WINDOW);
        let hands = read(HANDS_WINDOW);
        if let Err(error) = &main {
            self.profile_error = localized_error("settings.load_error", error);
        }
        if let Err(error) = &keyboard {
            self.profile_error = localized_error("settings.load_error", error);
        }
        if let Err(error) = &hands {
            self.profile_error = localized_error("settings.load_error", error);
        }
        if main.is_err() || keyboard.is_err() || hands.is_err() {
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
            return;
        }
        let needs_defaults = main.as_ref().is_ok_and(Option::is_none)
            || keyboard.as_ref().is_ok_and(Option::is_none)
            || hands.as_ref().is_ok_and(Option::is_none);
        let main = main
            .ok()
            .flatten()
            .unwrap_or_else(|| default_window_geometry(MAIN_WINDOW, true));
        let keyboard = keyboard.ok().flatten().unwrap_or_else(|| {
            default_window_geometry(
                KEYBOARD_WINDOW,
                if initial { self.show_keyboard } else { true },
            )
        });
        self.keyboard_input
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .viewport = None;
        self.show_keyboard = keyboard.visible;
        let hands = hands
            .ok()
            .flatten()
            .unwrap_or_else(|| default_window_geometry(HANDS_WINDOW, false));
        self.show_hands = hands.visible;
        self.hands_input
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .viewport = None;
        self.window_placement = Some(WindowPlacementState {
            profile_id: self.users.active_profile_id().to_owned(),
            main,
            keyboard,
            hands,
            hands_builder: hands,
            hands_restore_pending: hands.visible,
            keyboard_builder: keyboard,
            keyboard_builder_scale: keyboard
                .pixels_per_point
                .unwrap_or_else(|| ctx.pixels_per_point()),
            keyboard_restore_pending: keyboard.visible,
            monitor_areas: window_monitors::monitor_work_areas(ctx.pixels_per_point()),
            monitor_scale: ctx.pixels_per_point(),
            last_monitor_check: Instant::now(),
            dirty: needs_defaults,
            changed_at: Instant::now(),
            settling_frames: 3,
        });
        self.apply_window_placement(ctx);
        if needs_defaults {
            let _ = self.flush_window_placement();
        }
    }

    fn apply_window_placement(&self, ctx: &egui::Context) {
        let Some(state) = &self.window_placement else {
            return;
        };
        let can_position = ctx.input(|i| i.viewport().outer_rect.is_some());
        let areas = &state.monitor_areas;
        for (id, geometry) in [
            (egui::ViewportId::ROOT, state.main),
            (
                egui::ViewportId::from_hash_of("keyboard-window"),
                state.keyboard,
            ),
            (egui::ViewportId::from_hash_of("hands-window"), state.hands),
        ] {
            if (id == egui::ViewportId::from_hash_of("keyboard-window") && !self.show_keyboard)
                || (id == egui::ViewportId::from_hash_of("hands-window") && !self.show_hands)
            {
                continue;
            }
            let scale = if id == egui::ViewportId::ROOT {
                ctx.pixels_per_point()
            } else {
                viewport_scale(ctx, id).unwrap_or(ctx.pixels_per_point())
            };
            let adjusted = areas_at_scale(areas, state.monitor_scale, scale);
            apply_one_window(ctx, id, geometry, scale, &adjusted, can_position);
        }
        ctx.request_repaint();
    }

    fn update_window_placement(&mut self, ctx: &egui::Context) {
        let active = self.users.active_profile_id();
        if self
            .window_placement
            .as_ref()
            .is_none_or(|state| state.profile_id != active)
        {
            let initial = self.window_placement.is_none();
            self.restore_window_placement(ctx, initial);
            return;
        }
        let state = self
            .window_placement
            .as_mut()
            .expect("placement initialized");
        if state.settling_frames > 0 {
            state.settling_frames -= 1;
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
            return;
        }
        let (root_info, root_size, keyboard_info) = ctx.input(|i| {
            (
                i.viewport().clone(),
                i.content_rect().size(),
                i.raw
                    .viewports
                    .get(&egui::ViewportId::from_hash_of("keyboard-window"))
                    .cloned(),
            )
        });
        let keyboard_snapshot = self
            .keyboard_input
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .viewport
            .clone();
        if self.show_keyboard && state.keyboard_restore_pending {
            let id = egui::ViewportId::from_hash_of("keyboard-window");
            if let Some(scale) = viewport_scale(ctx, id) {
                let areas = areas_at_scale(&state.monitor_areas, state.monitor_scale, scale);
                apply_one_window(
                    ctx,
                    id,
                    state.keyboard,
                    scale,
                    &areas,
                    root_info.outer_rect.is_some(),
                );
                state.keyboard_restore_pending = false;
                state.settling_frames = 3;
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
                return;
            }
        }
        let hands_snapshot = self
            .hands_input
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .viewport
            .clone();
        if self.show_hands && state.hands_restore_pending {
            let id = egui::ViewportId::from_hash_of("hands-window");
            if let Some(scale) = viewport_scale(ctx, id) {
                let areas = areas_at_scale(&state.monitor_areas, state.monitor_scale, scale);
                apply_one_window(
                    ctx,
                    id,
                    state.hands,
                    scale,
                    &areas,
                    root_info.outer_rect.is_some(),
                );
                state.hands_restore_pending = false;
                state.settling_frames = 3;
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
                return;
            }
        }
        let old_hands = state.hands;
        if self.show_hands
            && let Some((info, size)) = hands_snapshot.as_ref()
        {
            sample_window(&mut state.hands, info, *size, ctx.zoom_factor());
        }
        state.hands.visible = self.show_hands;
        let old_main = state.main;
        let old_keyboard = state.keyboard;
        sample_window(&mut state.main, &root_info, root_size, ctx.zoom_factor());
        if self.show_keyboard {
            if let Some((info, size)) = keyboard_snapshot.as_ref() {
                sample_window(&mut state.keyboard, info, *size, ctx.zoom_factor());
            } else if let Some(info) = keyboard_info.as_ref() {
                let size = info.inner_rect.map_or(
                    egui::vec2(state.keyboard.rect.width, state.keyboard.rect.height),
                    |r| r.size(),
                );
                sample_window(&mut state.keyboard, info, size, ctx.zoom_factor());
            }
        }
        state.keyboard.visible = self.show_keyboard;
        if old_main != state.main || old_keyboard != state.keyboard || old_hands != state.hands {
            state.dirty = true;
            state.changed_at = Instant::now();
        }
        let areas = if state.last_monitor_check.elapsed() >= std::time::Duration::from_secs(1) {
            state.last_monitor_check = Instant::now();
            window_monitors::monitor_work_areas(ctx.pixels_per_point())
        } else {
            Vec::new()
        };
        let monitors_changed = !areas.is_empty() && areas != state.monitor_areas;
        if monitors_changed {
            state.monitor_areas = areas;
            state.monitor_scale = ctx.pixels_per_point();
            state.hands_builder = state.hands;
            state.hands_restore_pending = self.show_hands;
            state.keyboard_builder = state.keyboard;
            state.keyboard_builder_scale = state
                .keyboard
                .pixels_per_point
                .unwrap_or_else(|| ctx.pixels_per_point());
            state.keyboard_restore_pending = self.show_keyboard;
            state.settling_frames = 3;
        }
        let should_save =
            state.dirty && state.changed_at.elapsed() >= std::time::Duration::from_secs(1);
        if monitors_changed {
            self.apply_window_placement(ctx);
        }
        if should_save {
            let _ = self.flush_window_placement();
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(250));
    }

    fn reset_window_placement(&mut self, ctx: &egui::Context) {
        for id in [MAIN_WINDOW, KEYBOARD_WINDOW, HANDS_WINDOW] {
            if let Err(error) = self.users.set_window_geometry(id, None) {
                self.profile_error = localized_error("settings.save_error", error);
                return;
            }
        }
        // Record the default visibility so a legacy global setting cannot
        // reappear after a reset and restart.
        if let Err(error) = self.users.set_window_geometry(
            KEYBOARD_WINDOW,
            Some(default_window_geometry(KEYBOARD_WINDOW, true)),
        ) {
            self.profile_error = localized_error("settings.save_error", error);
            return;
        }
        self.keyboard_input
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .viewport = None;
        self.hands_input
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .viewport = None;
        self.show_keyboard = true;
        self.show_hands = false;
        self.window_placement = Some(WindowPlacementState {
            profile_id: self.users.active_profile_id().to_owned(),
            main: default_window_geometry(MAIN_WINDOW, true),
            keyboard: default_window_geometry(KEYBOARD_WINDOW, true),
            hands: default_window_geometry(HANDS_WINDOW, false),
            hands_builder: default_window_geometry(HANDS_WINDOW, false),
            hands_restore_pending: false,
            keyboard_builder: default_window_geometry(KEYBOARD_WINDOW, true),
            keyboard_builder_scale: ctx.pixels_per_point(),
            keyboard_restore_pending: true,
            monitor_areas: window_monitors::monitor_work_areas(ctx.pixels_per_point()),
            monitor_scale: ctx.pixels_per_point(),
            last_monitor_check: Instant::now(),
            dirty: false,
            changed_at: Instant::now(),
            settling_frames: 3,
        });
        self.apply_window_placement(ctx);
    }

    fn sync_profile_language(&mut self) {
        localization::set_language(
            self.users
                .active_profile()
                .map_or("RU", |profile| profile.interface_language.as_str()),
        );
        self.catalog.refresh_diagnostics();
        self.content_language = self
            .users
            .active_profile()
            .and_then(|profile| ContentLanguage::parse(&profile.content_language))
            .unwrap_or(ContentLanguage::Russian);
        self.selected_lessons = std::array::from_fn(|i| {
            self.users.active_profile().and_then(|profile| {
                profile
                    .selected_lessons
                    .get(ContentLanguage::ALL[i].code())
                    .cloned()
            })
        });
    }

    fn sync_profile_training(&mut self) {
        self.selected_mode = self
            .users
            .active_profile()
            .and_then(|profile| profile.selected_mode.as_deref())
            .and_then(|key| TrainingMode::ALL.into_iter().find(|mode| mode.key() == key))
            .unwrap_or_default();
        self.english_layout = self
            .users
            .active_profile()
            .and_then(|profile| profile.selected_layout.as_deref())
            == Some("layout.en");
        if matches!(
            self.selected_mode,
            TrainingMode::Phrases | TrainingMode::Letters
        ) && self.catalog.phrases(self.content_language).is_empty()
        {
            self.selected_mode = TrainingMode::Lessons;
        }
    }

    fn persist_training_selection(&mut self) {
        let layout = if self.english_layout {
            "layout.en"
        } else {
            "layout.ru"
        };
        if let Err(error) = self
            .users
            .set_training_selection(self.selected_mode.key(), layout)
        {
            self.profile_error = error.to_string();
        }
    }
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        cc.egui_ctx
            .options_mut(|options| options.zoom_with_keyboard = false);
        training_view::install_text_font(&cc.egui_ctx);
        let keyboard_setting_path = keyboard_setting_path();
        let mut show_keyboard = load_keyboard_setting_from(keyboard_setting_path.as_deref());
        let (users, load_error) = match UserStore::load() {
            Ok(users) => (users, None),
            Err(error) => {
                let recovered_path = std::env::var_os("APPDATA")
                    .map(PathBuf::from)
                    .unwrap_or_else(std::env::temp_dir)
                    .join("Staminator")
                    .join("profiles-recovered.json");
                let users = UserStore::load_from(&recovered_path).unwrap_or_else(|_| {
                    let unique = recovered_path
                        .with_file_name(format!("profiles-recovered-{}.json", std::process::id()));
                    UserStore::new_at(unique)
                });
                (users, Some(error.to_string()))
            }
        };
        localization::set_language(
            users
                .active_profile()
                .map_or("RU", |profile| profile.interface_language.as_str()),
        );
        let mut profile_error = load_error
            .map(|error| localized_error("profile.load_error", error))
            .unwrap_or_default();
        let mut catalog = ContentCatalog::load();
        match users.database() {
            Ok(Some(mut database)) => {
                match database.get_app_setting("show_keyboard") {
                    Ok(Some(value)) => show_keyboard = value != "false",
                    Ok(None) => {
                        if let Err(error) =
                            database.set_app_setting("show_keyboard", &show_keyboard.to_string())
                        {
                            profile_error = localized_error(
                                "settings.save_error",
                                localization::storage_error(&error),
                            );
                        }
                    }
                    Err(error) => {
                        profile_error = localized_error(
                            "settings.load_error",
                            localization::storage_error(&error),
                        )
                    }
                }
                if let Err(error) = sync_catalog_with_database(&mut catalog, &mut database) {
                    profile_error =
                        localized_error("lessons.load_error", localization::storage_error(&error));
                }
            }
            Ok(None) => {}
            Err(error) => profile_error = localized_error("database.open_error", error),
        }
        if let Some(root) = users.keyboard_directory().parent()
            && let Err(error) = AudioResources::new(root).ensure_directories()
        {
            let message = error.to_string();
            if !profile_error.is_empty() {
                profile_error.push('\n');
            }
            profile_error.push_str(&message);
        }
        let mut app = Self::from_parts(
            catalog,
            show_keyboard,
            keyboard_setting_path,
            users,
            profile_error,
            sound::play,
        );
        app.music_available = true;
        app.sync_profile_training();
        app.restore_external_text();
        app.play_event(SoundEvent::Hello);
        app
    }

    fn from_parts(
        catalog: ContentCatalog,
        show_keyboard: bool,
        keyboard_setting_path: Option<PathBuf>,
        users: UserStore,
        profile_error: String,
        play_sound: fn(SoundEvent),
    ) -> Self {
        let keyboard_manager = keyboard_manager::KeyboardManager::new(users.keyboard_directory());
        Self {
            play_sound,
            sound_effects: None,
            goodbye_pending: None,
            goodbye_finished: false,
            sound_profile_id: String::new(),
            music: None,
            music_profile_id: String::new(),
            music_available: false,
            selected_mode: users
                .active_profile()
                .and_then(|profile| profile.selected_mode.as_deref())
                .and_then(|key| TrainingMode::ALL.into_iter().find(|mode| mode.key() == key))
                .unwrap_or_default(),
            english_layout: users
                .active_profile()
                .and_then(|profile| profile.selected_layout.as_deref())
                == Some("layout.en"),
            content_language: users
                .active_profile()
                .and_then(|profile| ContentLanguage::parse(&profile.content_language))
                .unwrap_or(ContentLanguage::Russian),
            catalog,
            selected_content: [0; 20],
            selected_lessons: std::array::from_fn(|i| {
                users.active_profile().and_then(|profile| {
                    profile
                        .selected_lessons
                        .get(ContentLanguage::ALL[i].code())
                        .cloned()
                })
            }),
            chooser_open: false,
            chooser_filter: String::new(),
            chooser_preview: None,
            lesson_editor: None,
            phrase_editor: None,
            external_path: None,
            external_text: String::new(),
            external_error: String::new(),
            external_file_changed: false,
            external_source: None,
            external_reader: None,
            external_positions: VecDeque::new(),
            external_start: 0,
            generation: 0,
            session: None,
            session_text: String::new(),
            phrase_sequence: None,
            started_at: Instant::now(),
            last_result: None,
            show_keyboard,
            keyboard_manager,
            show_hands: false,
            hands_input: Arc::default(),
            last_hands_state: None,
            window_placement: None,
            keyboard_input: Arc::default(),
            last_keyboard_state: None,
            scale_profile_id: String::new(),
            window_scales: [1.0; 3],
            keyboard_setting_path,
            result_open: false,
            result_completed: false,
            result_title: String::new(),
            result_recorded: false,
            users,
            profiles_open: false,
            profile_management_open: false,
            legacy_import_view: legacy_import_view::ImportView::default(),
            legacy_import_preview: None,
            legacy_media_preview: None,
            media_scan_generation: 0,
            media_scan: None,
            media_commit: None,
            profile_management_target: String::new(),
            profile_delete_confirmation: None,
            progress_open: false,
            profile_name_input: String::new(),
            profile_error,
            lesson_transfer_error: String::new(),
            background_open: false,
            background_selection: None,
            background_texture: None,
            background_error: String::new(),
            background_files: Vec::new(),
            audio_open: false,
            audio_counts: None,
            audio_error: String::new(),
        }
    }

    fn refresh_audio_counts(&mut self) {
        let sound_directory = self.audio_resource_paths().sounds();
        #[cfg(test)]
        let resources = AudioResources::new(self.users.keyboard_directory());
        #[cfg(not(test))]
        let resources = {
            let Some(root) = self.users.keyboard_directory().parent().map(PathBuf::from) else {
                self.audio_error = localization::tr("audio.path_error").to_owned();
                return;
            };
            AudioResources::new(root)
        };
        let result = resources.ensure_directories().and_then(|()| {
            let mut sound_count = AudioResources::files(&resources.sounds())?.len();
            for name in ["Start", "Good", "Bad", "Laugh", "Hello", "Bye"] {
                match AudioResources::files(&resources.sounds().join(name)) {
                    Ok(files) => sound_count += files.len(),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            Ok((
                sound_count,
                AudioResources::files(&resources.music())?.len(),
            ))
        });
        match result {
            Ok(counts) => {
                self.audio_counts = Some(counts);
                self.audio_error.clear();
            }
            Err(error) => self.audio_error = localized_error("audio.scan_error", error),
        }
        if let Some(effects) = &mut self.sound_effects {
            effects.refresh(sound_directory);
        }
        if let Some(music) = &self.music
            && let Err(error) = music.refresh()
        {
            self.audio_error = error;
        }
    }

    fn sync_music(&mut self) {
        if !self.music_available {
            return;
        }
        let profile_id = self.users.active_profile_id().to_owned();
        if self.music_profile_id != profile_id || self.music.is_none() {
            let settings = match self.users.audio_settings() {
                Ok(settings) => settings,
                Err(error) => {
                    self.audio_error = localized_error("settings.load_error", error);
                    return;
                }
            };
            let volume = f32::from(settings.music_volume) / 100.0;
            if let Some(music) = &self.music {
                if let Err(error) = music
                    .set_volume(volume)
                    .and_then(|()| music.set_enabled(settings.music_enabled))
                {
                    self.audio_error = error;
                    return;
                }
            } else {
                self.music = Some(MusicService::new(
                    self.audio_resource_paths().music(),
                    settings.music_enabled,
                    volume,
                ));
            }
            self.music_profile_id = profile_id;
        }
        if let Some(error) = self.music.as_ref().and_then(MusicService::try_error) {
            self.audio_error = error;
        }
        if let Some(error) = self
            .sound_effects
            .as_ref()
            .and_then(sound::SoundEffects::try_error)
        {
            self.audio_error = error;
        }
    }

    fn ensure_sound_effects(&mut self) {
        let profile_id = self.users.active_profile_id().to_owned();
        if self.sound_effects.is_none() || self.sound_profile_id != profile_id {
            let settings = match self.users.audio_settings() {
                Ok(settings) => settings,
                Err(error) => {
                    self.audio_error = localized_error("settings.load_error", error);
                    return;
                }
            };
            let mut effects = sound::SoundEffects::with_system_player(
                self.audio_resource_paths().sounds(),
                self.play_sound,
            );
            effects.set_enabled(settings.effects_enabled);
            let _ = effects.set_volume(f32::from(settings.effects_volume) / 100.0);
            self.sound_effects = Some(effects);
            self.sound_profile_id = profile_id;
        }
    }

    fn play_event(&mut self, event: SoundEvent) {
        self.ensure_sound_effects();
        if let Some(effects) = &mut self.sound_effects {
            if let Some(error) = effects.try_error() {
                self.audio_error = error;
            }
            effects.play(event);
        }
    }

    fn show_audio_window(&mut self, ctx: &egui::Context) {
        let mut open = self.audio_open;
        let mut settings = match self.users.audio_settings() {
            Ok(settings) => settings,
            Err(error) => {
                self.audio_error = localized_error("settings.load_error", error);
                egui::Window::new(localization::tr("audio.title"))
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.colored_label(ui.visuals().error_fg_color, &self.audio_error);
                    });
                self.audio_open = open;
                return;
            }
        };
        let mut changed = false;
        egui::Window::new(localization::tr("audio.title"))
            .open(&mut open)
            .show(ctx, |ui| {
                crate::ui_style::apply(ui);
                ui.push_id("audio.effects", |ui| {
                    ui.heading(localization::tr("audio.effects"));
                    changed |= ui
                        .checkbox(
                            &mut settings.effects_enabled,
                            localization::tr("audio.enabled"),
                        )
                        .changed();
                    changed |= ui
                        .add(
                            egui::Slider::new(&mut settings.effects_volume, 0..=100)
                                .text(localization::tr("audio.volume")),
                        )
                        .changed();
                });
                ui.separator();
                ui.push_id("audio.music", |ui| {
                    ui.heading(localization::tr("audio.music"));
                    changed |= ui
                        .checkbox(
                            &mut settings.music_enabled,
                            localization::tr("audio.enabled"),
                        )
                        .changed();
                    changed |= ui
                        .add(
                            egui::Slider::new(&mut settings.music_volume, 0..=100)
                                .text(localization::tr("audio.volume")),
                        )
                        .changed();
                });
                ui.label(localization::tr("audio.system_volume_note"));
                let resources = self.audio_resource_paths();
                ui.label(localization::format(
                    "audio.effects_path",
                    &FormatArgs::new().insert("path", resources.sounds().display()),
                ));
                ui.label(localization::format(
                    "audio.music_path",
                    &FormatArgs::new().insert("path", resources.music().display()),
                ));
                if let Some((effects, music)) = self.audio_counts {
                    ui.label(localization::format(
                        "audio.file_counts",
                        &FormatArgs::new()
                            .insert("effects", effects)
                            .insert("music", music),
                    ));
                }
                if ui.button(localization::tr("audio.refresh")).clicked() {
                    self.refresh_audio_counts();
                }
                if !self.audio_error.is_empty() {
                    ui.colored_label(ui.visuals().error_fg_color, &self.audio_error);
                }
            });
        self.audio_open = open;
        if changed {
            match self.users.set_audio_settings(settings) {
                Ok(()) => {
                    let profile_id = self.users.active_profile_id().to_owned();
                    self.apply_cached_audio_settings(&profile_id, settings);
                }
                Err(error) => self.audio_error = localized_error("settings.save_error", error),
            }
        }
    }

    fn audio_resource_paths(&self) -> AudioResources {
        #[cfg(test)]
        {
            AudioResources::new(self.users.keyboard_directory())
        }
        #[cfg(not(test))]
        {
            AudioResources::new(
                self.users
                    .keyboard_directory()
                    .parent()
                    .unwrap_or_else(|| std::path::Path::new(".")),
            )
        }
    }

    fn legacy_media_background_directory(&self) -> PathBuf {
        #[cfg(test)]
        {
            self.users.keyboard_directory().join("Backgrounds")
        }
        #[cfg(not(test))]
        {
            background::directory()
        }
    }

    fn legacy_media_destination(&self, kind: legacy_media::MediaKind) -> PathBuf {
        let audio = self.audio_resource_paths();
        match kind {
            legacy_media::MediaKind::Music => audio.music(),
            legacy_media::MediaKind::ErrorSound => audio.sounds(),
            legacy_media::MediaKind::StartSound => audio.sounds().join("Start"),
            legacy_media::MediaKind::GoodSound => audio.sounds().join("Good"),
            legacy_media::MediaKind::BadSound => audio.sounds().join("Bad"),
            legacy_media::MediaKind::LaughSound => audio.sounds().join("Laugh"),
            legacy_media::MediaKind::HelloSound => audio.sounds().join("Hello"),
            legacy_media::MediaKind::ByeSound => audio.sounds().join("Bye"),
            legacy_media::MediaKind::Background => self.legacy_media_background_directory(),
        }
    }

    fn apply_cached_audio_settings(
        &mut self,
        profile_id: &str,
        settings: user_store::AudioSettings,
    ) {
        if self.sound_profile_id == profile_id
            && let Some(effects) = &mut self.sound_effects
        {
            effects.set_enabled(settings.effects_enabled);
            if let Err(error) = effects.set_volume(f32::from(settings.effects_volume) / 100.0) {
                self.audio_error = error;
            }
        }
        if self.music_profile_id == profile_id
            && let Some(music) = &self.music
            && let Err(error) = music
                .set_volume(f32::from(settings.music_volume) / 100.0)
                .and_then(|()| music.set_enabled(settings.music_enabled))
        {
            self.audio_error = error;
        }
    }

    fn refresh_background(&mut self, ctx: &egui::Context) {
        let settings = self
            .users
            .background_settings()
            .cloned()
            .unwrap_or_default();
        let selection = (settings.use_builtin, settings.image_path);
        if self.background_selection.as_ref() != Some(&selection) {
            self.background_selection = Some(selection.clone());
            self.background_texture = None;
            self.background_error.clear();
            let loaded = if selection.0 {
                Some(background::load_builtin(ctx))
            } else {
                selection
                    .1
                    .as_deref()
                    .map(|path| background::load(ctx, path))
            };
            if let Some(result) = loaded {
                match result {
                    Ok(texture) => self.background_texture = Some(texture),
                    Err(error) => {
                        self.background_error =
                            format!("{}: {}", localization::tr("background.error"), error)
                    }
                }
            }
        }
    }

    fn show_background_window(&mut self, ctx: &egui::Context) {
        let mut open = self.background_open;
        let mut settings = self
            .users
            .background_settings()
            .cloned()
            .unwrap_or_default();
        let mut changed = false;
        egui::Window::new(localization::tr("background.title"))
            .open(&mut open)
            .show(ctx, |ui| {
                crate::ui_style::apply(ui);
                egui::ScrollArea::vertical()
                    .id_salt("show_background_window_content")
                    .show(ui, |ui| {
                        if ui
                            .selectable_label(
                                settings.use_builtin,
                                localization::tr("background.builtin"),
                            )
                            .clicked()
                        {
                            settings.use_builtin = true;
                            settings.image_path = None;
                            changed = true;
                        }
                        if ui
                            .selectable_label(
                                !settings.use_builtin && settings.image_path.is_none(),
                                localization::tr("background.color"),
                            )
                            .clicked()
                        {
                            settings.image_path = None;
                            settings.use_builtin = false;
                            changed = true;
                        }
                        if ui.button(localization::tr("background.choose")).clicked()
                            && let Some(path) = rfd::FileDialog::new()
                                .add_filter("PNG / JPEG", &["png", "jpg", "jpeg"])
                                .pick_file()
                        {
                            settings.image_path = Some(path);
                            settings.use_builtin = false;
                            changed = true;
                        }
                        if let Some(path) = &settings.image_path {
                            ui.label(path.display().to_string());
                        }
                        ui.horizontal_wrapped(|ui| {
                            if ui.button(localization::tr("background.refresh")).clicked() {
                                let _ = fs::create_dir_all(background::directory());
                                self.background_files =
                                    background::images_in(&background::directory());
                                self.background_selection = None;
                            }
                            ui.small(background::directory().display().to_string());
                        });
                        for path in &self.background_files {
                            if ui
                                .selectable_label(
                                    settings.image_path.as_ref() == Some(path),
                                    path.file_name().unwrap_or_default().to_string_lossy(),
                                )
                                .clicked()
                            {
                                settings.image_path = Some(path.clone());
                                settings.use_builtin = false;
                                changed = true;
                            }
                        }
                        ui.horizontal_wrapped(|ui| {
                            for (value, key) in [
                                (user_store::BackgroundPlacement::Fit, "background.fit"),
                                (user_store::BackgroundPlacement::Fill, "background.fill"),
                                (user_store::BackgroundPlacement::Tile, "background.tile"),
                            ] {
                                changed |= ui
                                    .selectable_value(
                                        &mut settings.placement,
                                        value,
                                        localization::tr(key),
                                    )
                                    .changed();
                            }
                        });
                        changed |= ui
                            .add(
                                egui::Slider::new(&mut settings.dim_percent, 0..=100)
                                    .text(localization::tr("background.dim")),
                            )
                            .changed();
                        if !self.background_error.is_empty() {
                            ui.colored_label(ui.visuals().error_fg_color, &self.background_error);
                        }
                        let (rect, _) = ui.allocate_exact_size(
                            egui::vec2(ui.available_width().min(320.0), 120.0),
                            egui::Sense::hover(),
                        );
                        ui.painter()
                            .rect_filled(rect, 0.0, egui::Color32::from_rgb(67, 76, 82));
                        if let Some(texture) = &self.background_texture {
                            background::paint(
                                ui,
                                rect,
                                texture,
                                background_mode(settings.placement),
                                (u16::from(settings.dim_percent.min(100)) * 255 / 100) as u8,
                            );
                        }
                    });
            });
        self.background_open = open;
        if changed {
            if let Err(error) = self.users.set_background_settings(settings) {
                self.profile_error = error.to_string();
            }
            self.refresh_background(ctx);
        }
    }

    fn persist_keyboard_setting(&mut self) {
        if let Some(state) = &mut self.window_placement {
            state.keyboard.visible = self.show_keyboard;
            state.keyboard_builder = state.keyboard;
            state.keyboard_builder_scale = state
                .keyboard
                .pixels_per_point
                .unwrap_or(state.keyboard_builder_scale);
            state.keyboard_restore_pending = self.show_keyboard;
            state.dirty = true;
            state.changed_at = Instant::now();
            if !self.show_keyboard {
                self.keyboard_input
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .viewport = None;
            }
            let _ = self.flush_window_placement();
            return;
        }
        match self.users.database() {
            Ok(Some(mut database)) => {
                if let Err(error) =
                    database.set_app_setting("show_keyboard", &self.show_keyboard.to_string())
                {
                    self.profile_error =
                        localized_error("settings.save_error", localization::storage_error(&error));
                }
            }
            Ok(None) => {
                save_keyboard_setting_to(self.keyboard_setting_path.as_deref(), self.show_keyboard)
            }
            Err(error) => self.profile_error = localized_error("settings.save_error", error),
        }
    }

    fn persist_hands_setting(&mut self) {
        if let Some(state) = &mut self.window_placement {
            state.hands.visible = self.show_hands;
            state.hands_builder = state.hands;
            state.hands_restore_pending = self.show_hands;
            state.dirty = true;
            state.changed_at = Instant::now();
            if !self.show_hands {
                self.hands_input
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .viewport = None;
            }
            let _ = self.flush_window_placement();
        }
    }

    fn take_keyboard_input(&mut self) -> Vec<egui::Event> {
        let (events, close_requested) = {
            let mut queue = self
                .keyboard_input
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                std::mem::take(&mut queue.events),
                std::mem::take(&mut queue.close_requested),
            )
        };
        if close_requested && self.show_keyboard {
            self.show_keyboard = false;
            self.persist_keyboard_setting();
        }
        events
    }

    fn language(&self) -> ContentLanguage {
        self.content_language
    }

    fn content_slot(&self) -> usize {
        self.content_language.index() * 2 + usize::from(self.selected_mode == TrainingMode::Phrases)
    }

    fn items(&self) -> &[Exercise] {
        match self.selected_mode {
            TrainingMode::Phrases => self.catalog.phrases(self.language()),
            _ => self.catalog.lessons(self.language()),
        }
    }

    fn current_index(&self) -> usize {
        if self.selected_mode == TrainingMode::Lessons {
            let language = self.language().index();
            self.selected_lessons[language]
                .as_deref()
                .and_then(|id| self.catalog.lesson_index(self.language(), id))
                .unwrap_or(0)
        } else {
            self.selected_content[self.content_slot()].min(self.items().len().saturating_sub(1))
        }
    }

    fn current_exercise(&self) -> Option<&Exercise> {
        self.items().get(self.current_index())
    }

    fn exercise(&self) -> &str {
        match self.selected_mode {
            TrainingMode::Lessons | TrainingMode::Phrases => {
                self.current_exercise().map_or("", |item| &item.text)
            }
            TrainingMode::ExternalText => &self.external_text,
            _ => "",
        }
    }

    fn content_mode(&self) -> bool {
        matches!(
            self.selected_mode,
            TrainingMode::Lessons | TrainingMode::Phrases
        )
    }

    fn current_label(&self) -> String {
        match self.selected_mode {
            TrainingMode::Lessons | TrainingMode::Phrases => self.current_exercise().map_or_else(
                || localization::tr("mode.empty_text"),
                |item| item.name.clone(),
            ),
            TrainingMode::Letters if self.catalog.phrases(self.language()).is_empty() => {
                localization::tr("mode.empty_phrases")
            }
            TrainingMode::Letters => localization::tr("mode.letters"),
            TrainingMode::AllKeys if self.catalog.all_keys(self.english_layout).is_empty() => {
                localization::tr("mode.empty_keys")
            }
            TrainingMode::AllKeys => localization::tr("mode.all-keys"),
            TrainingMode::ExternalText => self
                .external_path
                .as_ref()
                .and_then(|path| path.file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| localization::tr("mode.external_unselected")),
        }
    }

    fn generated_text(&mut self) -> String {
        self.generation = self.generation.wrapping_add(1);
        let seed = self.now_ms().wrapping_add(self.generation);
        match self.selected_mode {
            TrainingMode::Letters => {
                let phrases = self.catalog.phrases(self.language());
                if phrases.is_empty() {
                    String::new()
                } else {
                    generated_modes::letters_from_phrases(phrases, seed)
                }
            }
            TrainingMode::AllKeys => {
                let keys = self.catalog.all_keys(self.english_layout);
                if keys.is_empty() {
                    String::new()
                } else {
                    generated_modes::all_keys(&keys, seed)
                }
            }
            _ => String::new(),
        }
    }

    fn choose_external_text(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .set_title(localization::tr("file.open_training_text"))
            .pick_file()
        {
            self.load_external_text(path);
        }
    }

    fn load_external_text(&mut self, path: PathBuf) {
        self.external_file_changed = false;
        match external_text::ExternalFile::open(&path) {
            Ok(source) => {
                if source.char_count() == 0 {
                    self.external_error = localization::tr("file.no_training_text");
                } else {
                    self.external_path = Some(path);
                    self.external_source = Some(source);
                    self.external_start = 0;
                    self.external_error.clear();
                    self.external_file_changed = false;
                    self.session = None;
                    self.last_result = None;
                    self.result_open = false;
                    match self.prepare_external() {
                        Ok(()) => self.save_external_progress(),
                        Err(error) => {
                            self.external_error = localized_error("file.read_error", error)
                        }
                    }
                }
            }
            Err(error) => self.external_error = localized_error("file.open_error", error),
        }
    }

    fn restore_external_text(&mut self) {
        self.content_language = self
            .users
            .active_profile()
            .and_then(|profile| ContentLanguage::parse(&profile.content_language))
            .unwrap_or(ContentLanguage::Russian);
        self.external_path = None;
        self.external_text.clear();
        self.external_source = None;
        self.external_reader = None;
        self.external_positions.clear();
        self.external_start = 0;
        self.external_error.clear();
        self.external_file_changed = false;
        let Some(saved) = self
            .users
            .active_profile()
            .and_then(|p| p.external_text.clone())
        else {
            return;
        };
        match external_text::ExternalFile::open(&saved.path) {
            Ok(source)
                if source.file_id().size == saved.size
                    && source.file_id().content_hash == saved.hash
                    && saved.encoding == "Utf8" =>
            {
                if let Ok(index) = source.index_at_byte(saved.position) {
                    self.external_start = index;
                    self.external_path = Some(saved.path);
                    self.external_source = Some(source);
                    if let Err(error) = self.prepare_external() {
                        self.external_error = localized_error("file.read_error", error);
                    }
                } else {
                    self.external_error = localization::tr("file.invalid_position");
                }
            }
            Ok(_) => {
                self.external_error = localization::tr("file.changed");
                self.external_file_changed = true;
            }
            Err(error) => self.external_error = localized_error("file.saved_open_error", error),
        }
    }

    fn save_external_progress(&mut self) {
        let Some(progress) = self.current_external_progress() else {
            return;
        };
        if let Err(error) = self.users.set_external_progress(progress) {
            self.external_error = localized_error("file.save_position_error", error);
        } else if let Err(error) = self.prepare_external() {
            self.external_error = localized_error("file.read_error", error);
        }
    }

    fn current_external_progress(&mut self) -> Option<user_store::ExternalProgress> {
        if self.selected_mode != TrainingMode::ExternalText {
            return None;
        }
        let Some(source) = &self.external_source else {
            return None;
        };
        let id = source.file_id();
        let position = self
            .external_positions
            .front()
            .map_or(id.size as usize, |range| range.start);
        match external_text::ExternalFile::open(id.path()) {
            Ok(current) if current.file_id() == id => {}
            Ok(_) => {
                self.external_error = localization::tr("file.changed");
                self.external_file_changed = true;
                return None;
            }
            Err(error) => {
                self.external_error = localized_error("file.validate_error", error);
                return None;
            }
        }
        Some(user_store::ExternalProgress {
            path: id.path().to_path_buf(),
            size: id.size,
            hash: id.content_hash,
            encoding: "Utf8".into(),
            position,
        })
    }

    fn set_external_position(&mut self, index: usize) {
        let Some(source) = &self.external_source else {
            return;
        };
        self.external_start = index.min(source.char_count());
        self.session = None;
        self.last_result = None;
        self.result_open = false;
        match self.prepare_external() {
            Ok(()) => self.save_external_progress(),
            Err(error) => self.external_error = localized_error("file.read_error", error),
        }
    }

    fn prepare_external(&mut self) -> std::io::Result<()> {
        self.external_reader = None;
        self.external_positions.clear();
        self.external_text.clear();
        let source = self
            .external_source
            .as_ref()
            .expect("external source exists");
        let mut reader = source.stream_at_index(self.external_start)?;
        let fragment = reader.next_fragment(512)?;
        if let Some(fragment) = fragment {
            self.external_text = fragment.text;
            self.external_positions.extend(fragment.byte_positions);
        }
        self.external_reader = Some(reader);
        Ok(())
    }

    fn select_content(&mut self, index: usize) {
        if !self.save_before_switch() {
            return;
        }
        let index = index.min(self.items().len().saturating_sub(1));
        if self.selected_mode == TrainingMode::Lessons {
            let language = self.language().index();
            self.selected_lessons[language] = self
                .catalog
                .lesson_id(self.language(), index)
                .map(str::to_owned);
            if self
                .users
                .active_profile()
                .is_some_and(|profile| profile.content_language == self.content_language.code())
                && let Some(id) = self.selected_lessons[language].as_deref()
                && let Err(error) = self.users.set_selected_lesson(id)
            {
                self.profile_error = error.to_string();
            }
        } else {
            self.selected_content[self.content_slot()] = index;
        }
        self.session = None;
        self.last_result = None;
        self.result_open = false;
    }

    fn advance_content(&mut self) -> bool {
        let next = self.current_index() + 1;
        if next < self.items().len() {
            self.select_content(next);
            true
        } else {
            false
        }
    }

    fn now_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis().min(u64::MAX as u128) as u64
    }

    fn start(&mut self) {
        if !self.save_before_switch() {
            return;
        }
        if self.selected_mode == TrainingMode::Phrases {
            self.generation = self.generation.wrapping_add(1);
            let slot = self.content_slot();
            self.phrase_sequence = Some(generated_modes::PhraseSequence::new(
                self.catalog.phrases(self.language()).len(),
                self.selected_content[slot],
                self.now_ms().wrapping_add(self.generation),
            ));
        } else {
            self.phrase_sequence = None;
        }
        self.session_text = match self.selected_mode {
            TrainingMode::Letters | TrainingMode::AllKeys => self.generated_text(),
            _ => self.exercise().to_owned(),
        };
        if self.session_text.is_empty() {
            return;
        }
        self.session = Some(Session::new(self.session_text.clone()));
        self.last_result = None;
        self.result_open = false;
        self.result_completed = false;
        self.result_recorded = false;
        self.play_event(SoundEvent::Start);
    }

    fn stop(&mut self) {
        let now = self.now_ms();
        if !self.session.as_ref().is_some_and(|session| {
            matches!(
                session.snapshot(now).state,
                SessionState::Ready | SessionState::Running | SessionState::Paused
            )
        }) {
            return;
        }
        self.result_title = self.session_result_title();
        if let Some(session) = &mut self.session {
            self.result_completed = session.remaining_chars() == 0;
            self.last_result = Some(session.stop(now));
            self.result_open = true;
        }
        self.play_result_sound();
    }

    fn check_time_limit(&mut self, now: u64) {
        if self.selected_mode != TrainingMode::Lessons
            && self
                .session
                .as_mut()
                .is_some_and(|session| session.check_time_limit(now, 300_000))
        {
            self.open_stopped_result();
        }
    }

    fn open_stopped_result(&mut self) {
        self.last_result = self.session.as_ref().map(Session::stats);
        self.result_completed = self
            .session
            .as_ref()
            .is_some_and(|s| s.remaining_chars() == 0);
        self.result_title = self.session_result_title();
        self.result_open = true;
        self.play_result_sound();
    }

    fn play_result_sound(&mut self) {
        let Some(stats) = &self.last_result else {
            return;
        };
        let layout = if self.english_layout {
            "layout.en"
        } else {
            "layout.ru"
        };
        let previous = self
            .users
            .active_records()
            .iter()
            .rev()
            .find(|record| record.layout == layout && record.cpm > 0.0)
            .map(|record| record.cpm as i128)
            .unwrap_or(0);
        let speed = i128::from(stats.cpm);
        let difference = if previous == 0 {
            speed
        } else {
            (speed - previous) * 100 / previous
        };
        let event = if difference > 1 {
            SoundEvent::Good
        } else if difference >= -1 || self.selected_mode != TrainingMode::ExternalText {
            SoundEvent::Laugh
        } else {
            SoundEvent::Bad
        };
        self.play_event(event);
    }

    fn accept_result(&mut self) -> bool {
        let progress = if !self.result_recorded {
            self.current_external_progress()
        } else {
            None
        };
        let refresh_external = progress.is_some();
        self.record_current_result(progress);
        if !self.result_recorded {
            return false;
        }
        if refresh_external && let Err(error) = self.prepare_external() {
            self.external_error = localized_error("file.read_error", error);
        }
        self.result_open = false;
        true
    }

    fn save_before_switch(&mut self) -> bool {
        if self.session.is_none() {
            return true;
        }
        if self.last_result.is_none() {
            self.stop();
            if self.last_result.is_none() {
                self.open_stopped_result();
            }
        }
        self.accept_result()
    }

    fn record_current_result(&mut self, progress: Option<user_store::ExternalProgress>) {
        if self.result_recorded {
            return;
        }
        let Some(stats) = &self.last_result else {
            return;
        };
        if stats.correct == 0 && stats.errors == 0 {
            if let Some(progress) = progress
                && let Err(error) = self.users.set_external_progress(progress)
            {
                self.profile_error = localized_error("file.save_position_error", error);
                return;
            }
            self.result_recorded = true;
            return;
        }
        let mode = self.selected_mode.key();
        let layout = if self.english_layout {
            "layout.en"
        } else {
            "layout.ru"
        };
        if let Err(error) = self.users.record_with_progress(
            user_store::ResultInput {
                mode,
                layout,
                exercise: &self.result_title,
                correct: stats.correct as u64,
                errors: stats.errors as u64,
                elapsed_ms: stats.elapsed_ms,
                cpm: stats.cpm as f64,
                error_percent: stats.error_percent,
            },
            progress,
            match self.session.as_ref().and_then(Session::stop_reason) {
                Some(StopReason::Manual) => "manual",
                Some(StopReason::TimeLimit) => "time_limit",
                Some(StopReason::Completed) => "completed",
                None => "unknown",
            },
        ) {
            self.profile_error = localized_error("result.save_error", error);
        } else {
            self.result_recorded = true;
        }
    }

    fn session_result_title(&self) -> String {
        if self.selected_mode == TrainingMode::Phrases {
            localization::tr("mode.phrases")
        } else {
            self.current_label()
        }
    }

    fn type_input_char(&mut self, ch: char, now: u64) {
        let at_boundary = self.session.as_ref().is_some_and(|session| {
            matches!(
                session.snapshot(now).state,
                SessionState::Ready | SessionState::Running
            ) && session.remaining_chars() == 1
                && session.next_expected() == Some(ch)
        });
        if self.selected_mode == TrainingMode::Phrases {
            let slot = self.content_slot();
            let phrases = self.catalog.phrases(self.language());
            if let Some(session) = &mut self.session
                && let Some(sequence) = &mut self.phrase_sequence
                && let Some(next_text) = append_next_phrase(
                    session,
                    phrases,
                    sequence,
                    &mut self.selected_content[slot],
                    ch,
                    now,
                )
            {
                self.session_text.push_str(&next_text);
            }
        } else if at_boundary
            && matches!(
                self.selected_mode,
                TrainingMode::Letters | TrainingMode::AllKeys
            )
        {
            let next_text = format!(" {}", self.generated_text());
            if self
                .session
                .as_mut()
                .is_some_and(|session| session.append_expected(&next_text))
            {
                self.session_text.push_str(&next_text);
            }
        } else if at_boundary
            && self.selected_mode == TrainingMode::ExternalText
            && let Some(reader) = &mut self.external_reader
        {
            match reader.next_fragment(512) {
                Ok(Some(fragment)) => {
                    if let Some(session) = &mut self.session
                        && session.append_expected(&fragment.text)
                    {
                        self.session_text.push_str(&fragment.text);
                        self.external_positions.extend(fragment.byte_positions);
                    }
                }
                Ok(None) => {}
                Err(error) => self.external_error = localized_error("file.read_error", error),
            }
        }
        if let Some(session) = &mut self.session {
            match session.type_char(ch, now) {
                Keystroke::Incorrect => self.play_event(SoundEvent::Error),
                Keystroke::Correct
                    if self.selected_mode == TrainingMode::ExternalText
                        && self.external_positions.pop_front().is_some() =>
                {
                    self.external_start += 1;
                }
                _ => {}
            }
        }
        if let Some(session) = &mut self.session
            && session.retain_recent(128) > 0
        {
            self.session_text = session.expected_text();
        }
    }

    fn toggle_pause(&mut self) {
        let now = self.now_ms();
        if let Some(session) = &mut self.session {
            match session.snapshot(now).state {
                SessionState::Ready | SessionState::Running => {
                    session.pause(now);
                    self.play_event(SoundEvent::Pause);
                }
                SessionState::Paused => {
                    session.resume(now);
                    self.play_event(SoundEvent::Start);
                }
                _ => {}
            }
        }
    }

    #[cfg(test)]
    fn handle_input(&mut self, ctx: &egui::Context) {
        let events = ctx.input(|input| input.events.clone());
        self.handle_input_events(ctx, events);
    }

    fn handle_input_events(&mut self, _ctx: &egui::Context, events: Vec<egui::Event>) {
        if self.result_open
            || self.background_open
            || self.audio_open
            || self.keyboard_manager.editing()
            || self.chooser_open
            || self.profiles_open
            || self.profile_management_open
            || self.legacy_import_view.open
            || self.profile_delete_confirmation.is_some()
            || self.lesson_editor.is_some()
            || self.phrase_editor.is_some()
        {
            return;
        }
        let now = self.now_ms();
        self.check_time_limit(now);
        if self.result_open {
            return;
        }
        let mut consume_space_text = false;
        for event in events {
            match event {
                egui::Event::Key {
                    key: egui::Key::Escape,
                    pressed: true,
                    repeat: false,
                    ..
                } => {
                    self.stop();
                }
                egui::Event::Key {
                    key: egui::Key::C,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } if modifiers.ctrl => self.stop(),
                // egui-winit converts Ctrl+C into Copy before emitting a Key event.
                egui::Event::Copy => self.stop(),
                egui::Event::Key {
                    key: egui::Key::Space | egui::Key::Enter,
                    pressed: true,
                    repeat: false,
                    ..
                } => {
                    let state = self.session.as_ref().map(|s| s.snapshot(now).state);
                    match state {
                        None | Some(SessionState::Stopped) => {
                            self.start();
                            consume_space_text = true;
                        }
                        Some(SessionState::Paused) => {
                            self.session.as_mut().unwrap().resume(now);
                            self.play_event(SoundEvent::Start);
                            consume_space_text = true;
                        }
                        _ => {}
                    }
                }
                egui::Event::Key {
                    key: egui::Key::F9,
                    pressed: true,
                    ..
                } => self.toggle_pause(),
                egui::Event::Text(text) | egui::Event::Ime(egui::ImeEvent::Commit(text)) => {
                    if self
                        .session
                        .as_ref()
                        .is_some_and(|s| s.snapshot(now).state == SessionState::Paused)
                    {
                        self.session.as_mut().unwrap().resume(now);
                        self.play_event(SoundEvent::Start);
                        continue;
                    }
                    for ch in text.chars() {
                        if ch == ' ' && consume_space_text {
                            consume_space_text = false;
                            continue;
                        }
                        self.type_input_char(ch, now);
                    }
                }
                _ => {}
            }
        }
        if self.last_result.is_none()
            && self
                .session
                .as_ref()
                .is_some_and(|session| session.snapshot(now).state == SessionState::Stopped)
        {
            self.open_stopped_result();
        }
    }

    fn import_lesson_from(&mut self, path: &std::path::Path) -> Result<(), String> {
        let lesson =
            storage_transfer::import_json_lesson(path).map_err(|error| error.to_string())?;
        let mut editor = content_editor::LessonEditor::new(&lesson.language);
        editor.lesson = lesson;
        self.lesson_editor = Some(editor);
        self.chooser_open = false;
        self.lesson_transfer_error.clear();
        Ok(())
    }

    fn export_lesson_to(&self, index: usize, path: &std::path::Path) -> Result<(), String> {
        let lesson = self
            .catalog
            .lesson_id(self.language(), index)
            .and_then(|id| self.catalog.lesson_document(id))
            .map(|(lesson, _)| lesson)
            .ok_or_else(|| localization::tr("lesson.unselected"))?;
        storage_transfer::export_json_lesson(lesson, path).map_err(|error| error.to_string())?;
        Ok(())
    }

    fn export_backup_to(&self, path: &std::path::Path) -> Result<(), String> {
        let database = self
            .users
            .database()
            .map_err(|error| error.to_string())?
            .ok_or_else(|| localization::tr("database.unavailable"))?;
        storage_transfer::export_database_backup(&database, path)
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    fn show_content_chooser(&mut self, ctx: &egui::Context) {
        let mut open = self.chooser_open;
        let mut chosen = None;
        let mut refresh = false;
        let mut create = false;
        let mut edit = false;
        let mut add_phrases = false;
        let mut import_lesson = false;
        let mut export_lesson = false;
        let mut clear_error = false;
        let filter = self.chooser_filter.trim().to_lowercase();
        let matches: Vec<_> = self
            .items()
            .iter()
            .enumerate()
            .filter(|(_, item)| filter.is_empty() || item.name.to_lowercase().contains(&filter))
            .map(|(index, item)| (index, item.name.clone()))
            .collect();
        let current = self
            .chooser_preview
            .or_else(|| Some(self.current_index()))
            .filter(|index| matches.iter().any(|(candidate, _)| candidate == index))
            .or_else(|| matches.first().map(|(index, _)| *index));
        egui::Window::new(if self.selected_mode == TrainingMode::Lessons {
            localization::tr("chooser.lessons_title")
        } else {
            localization::tr("chooser.phrases_title")
        })
        .open(&mut open)
        .default_size([620.0, 470.0])
        .show(ctx, |ui| {
            crate::ui_style::apply(ui);
            egui::ScrollArea::vertical()
                .id_salt("show_content_chooser_content")
                .show(ui, |ui| {
                    if self.selected_mode == TrainingMode::Lessons {
                        if !self.lesson_transfer_error.is_empty() {
                            ui.colored_label(
                                ui.visuals().error_fg_color,
                                &self.lesson_transfer_error,
                            );
                            clear_error = ui.button(localization::tr("clear-message")).clicked();
                        }
                        ui.horizontal_wrapped(|ui| {
                            refresh = ui.button(localization::tr("refresh-lessons")).clicked();
                            create = ui.button(localization::tr("create-lesson")).clicked();
                            edit = ui
                                .add_enabled(
                                    current.is_some(),
                                    egui::Button::new(localization::tr("edit-lesson")),
                                )
                                .clicked();
                        });
                        ui.horizontal_wrapped(|ui| {
                            import_lesson = ui.button(localization::tr("lesson-import")).clicked();
                            export_lesson = ui
                                .add_enabled(
                                    current.is_some(),
                                    egui::Button::new(localization::tr("lesson-export")),
                                )
                                .clicked();
                        });
                        if let Some(path) = self.catalog.user_lesson_path() {
                            ui.label(localization::format(
                                "chooser.user_folder",
                                &FormatArgs::new().insert("path", path.display()),
                            ));
                        }
                        if !self.catalog.lesson_diagnostics().is_empty() {
                            ui.colored_label(
                                ui.visuals().error_fg_color,
                                self.catalog.lesson_diagnostics(),
                            );
                        }
                    }
                    if self.selected_mode == TrainingMode::Phrases {
                        add_phrases = ui.button(localization::tr("add-phrases")).clicked();
                    }
                    ui.text_edit_singleline(&mut self.chooser_filter);
                    ui.label(localization::format(
                        "chooser.matches",
                        &FormatArgs::new().count(matches.len() as i64),
                    ));
                    let preview = current.and_then(|index| {
                        self.items().get(index).map(|item| (index, item.clone()))
                    });
                    let description = current.and_then(|index| {
                        (self.selected_mode == TrainingMode::Lessons)
                            .then_some(index)
                            .and_then(|index| self.catalog.lesson_id(self.language(), index))
                            .and_then(|id| self.catalog.lesson_document(id))
                            .and_then(|(lesson, _)| lesson.description.clone())
                    });
                    let mut preview_change = None;
                    let mut list_choice = None;
                    let mut detail_choice = None;
                    let mut list = |ui: &mut egui::Ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("chooser_list")
                            .max_height(300.0)
                            .show(ui, |ui| {
                                for (index, name) in &matches {
                                    let response = ui.selectable_label(
                                        Some(*index) == current,
                                        localization::visual_text(&format!(
                                            "{}. {}",
                                            index + 1,
                                            name
                                        )),
                                    );
                                    if response.double_clicked() {
                                        list_choice = Some(*index);
                                    } else if response.clicked() {
                                        preview_change = Some(*index);
                                    }
                                }
                            });
                    };
                    let mut details = |ui: &mut egui::Ui| {
                        if let Some((index, item)) = &preview {
                            ui.heading(localization::visual_text(&item.name));
                            if let Some(description) = &description {
                                ui.label(localization::visual_text(description));
                            }
                            egui::ScrollArea::vertical()
                                .id_salt("chooser_preview")
                                .max_height(240.0)
                                .show(ui, |ui| {
                                    ui.label(localization::visual_text(&item.text));
                                });
                            if ui.button(localization::tr("choose")).clicked() {
                                detail_choice = Some(*index);
                            }
                        }
                    };
                    if ui.available_width() < 600.0 {
                        list(ui);
                        ui.separator();
                        details(ui);
                    } else {
                        ui.columns(2, |columns| {
                            list(&mut columns[0]);
                            details(&mut columns[1]);
                        });
                    }
                    if let Some(index) = preview_change {
                        self.chooser_preview = Some(index);
                    }
                    chosen = list_choice.or(detail_choice);
                });
        });
        self.chooser_open = open;
        if clear_error {
            self.lesson_transfer_error.clear();
        }
        if import_lesson
            && let Some(path) = rfd::FileDialog::new()
                .add_filter("JSON", &["json"])
                .pick_file()
        {
            match self.import_lesson_from(&path) {
                Ok(()) => self.lesson_transfer_error.clear(),
                Err(error) => {
                    self.lesson_transfer_error = localized_error("lesson.import_error", error)
                }
            }
        }
        if export_lesson
            && let Some(current) = current
            && let Some(path) = rfd::FileDialog::new()
                .add_filter("JSON", &["json"])
                .set_file_name("lesson.json")
                .save_file()
        {
            match self.export_lesson_to(current, &path) {
                Ok(()) => self.lesson_transfer_error.clear(),
                Err(error) => {
                    self.lesson_transfer_error = localized_error("lesson.export_error", error)
                }
            }
        }
        if create {
            self.lesson_editor = Some(content_editor::LessonEditor::new(self.language().tag()));
            self.chooser_open = false;
        }
        if edit && let Some(current) = current {
            let id = self.catalog.lesson_id(self.language(), current);
            if let Ok(Some(_)) = self.users.database() {
                let mut editor = content_editor::LessonEditor::new(self.language().tag());
                match id.and_then(|id| self.catalog.lesson_document(id)) {
                    Some((lesson, _)) => {
                        editor.lesson = lesson.clone();
                        editor.path = Some(PathBuf::from(&lesson.id));
                    }
                    None => editor.error = localization::tr("lesson.choose_first"),
                }
                self.lesson_editor = Some(editor);
                self.chooser_open = false;
                return;
            }
            let item = stamina_data::load_lesson_catalog(self.catalog.lesson_roots())
                .lessons
                .into_iter()
                .find(|item| Some(item.lesson.id.as_str()) == id);
            let mut editor = content_editor::LessonEditor::new(self.language().tag());
            if let Some(item) = item {
                if self
                    .catalog
                    .user_lesson_path()
                    .is_some_and(|root| item.path.starts_with(root))
                {
                    editor.lesson = item.lesson;
                    editor.path = Some(item.path);
                } else {
                    editor.error = localization::tr("lesson.builtin_edit");
                }
            } else {
                editor.error = localization::tr("lesson.choose_first");
            }
            self.lesson_editor = Some(editor);
            self.chooser_open = false;
        }
        if add_phrases {
            self.phrase_editor = Some(content_editor::PhraseEditor::default());
            self.chooser_open = false;
        }
        if refresh {
            for (index, language) in ContentLanguage::ALL.into_iter().enumerate() {
                if self.selected_lessons[index].is_none() {
                    self.selected_lessons[index] =
                        self.catalog.lesson_id(language, 0).map(str::to_owned);
                }
            }
            match self.users.database() {
                Ok(Some(mut database)) => {
                    let mut refreshed_catalog = self.catalog.clone();
                    refreshed_catalog.refresh_lessons();
                    match sync_catalog_with_database(&mut refreshed_catalog, &mut database) {
                        Ok(()) => {
                            self.catalog = refreshed_catalog;
                            self.lesson_transfer_error.clear();
                        }
                        Err(error) => {
                            self.lesson_transfer_error = localized_error(
                                "lessons.load_error",
                                localization::storage_error(&error),
                            );
                        }
                    }
                }
                Ok(None) => {
                    self.catalog.refresh_lessons();
                    self.lesson_transfer_error.clear();
                }
                Err(error) => {
                    self.lesson_transfer_error = localized_error("database.open_error", error);
                }
            }
            self.session = None;
            self.last_result = None;
            self.result_open = false;
        }
        if let Some(index) = chosen {
            self.select_content(index);
            self.chooser_open = false;
            self.chooser_filter.clear();
            self.chooser_preview = None;
        }
    }

    fn show_content_editors(&mut self, ctx: &egui::Context) {
        if let Some(mut editor) = self.lesson_editor.take() {
            let mut open = true;
            if editor.show(ctx, &mut open) {
                if ContentLanguage::parse(&editor.lesson.language).is_none() {
                    editor.error = localization::tr("lesson.language_error");
                    self.lesson_editor = Some(editor);
                    return;
                }
                let database = match self.users.database() {
                    Ok(database) => database,
                    Err(error) => {
                        editor.error = localized_error("database.open_error", error);
                        self.lesson_editor = Some(editor);
                        return;
                    }
                };
                let result = if let Some(mut database) = database {
                    stamina_data::validate_json_lesson_typed(&editor.lesson)
                        .map_err(|e| localization::lesson_validation(&e))
                        .and_then(|()| {
                            let old_id = editor.path.as_ref().and_then(|p| p.to_str());
                            if old_id.is_some_and(|id| id != editor.lesson.id) {
                                return Err(localization::tr("lesson.id_change_error"));
                            }
                            match database
                                .lesson(&editor.lesson.id)
                                .map_err(|e| localization::storage_error(&e))?
                            {
                                Some(_) if old_id.is_none() => {
                                    return Err(localization::tr("lesson.id_exists"));
                                }
                                None if old_id.is_some() => {
                                    return Err(localization::tr("lesson.not_found"));
                                }
                                _ => {}
                            }
                            if let Some(id) = old_id {
                                if !database
                                    .update_user_lesson(id, &editor.lesson)
                                    .map_err(|e| localization::storage_error(&e))?
                                {
                                    return Err(localization::tr("lesson.not_editable"));
                                }
                                Ok(())
                            } else {
                                database
                                    .create_user_lesson(&editor.lesson)
                                    .map_err(|e| localization::storage_error(&e))
                            }
                        })
                        .map(|()| PathBuf::new())
                } else if let Some(root) = self.catalog.user_lesson_path() {
                    if let Some(path) = &editor.path {
                        stamina_data::edit_user_lesson(
                            root,
                            path,
                            self.catalog.lesson_roots(),
                            &editor.lesson,
                        )
                        .map_err(|e| localization::lesson_write_error(&e))
                    } else {
                        stamina_data::create_user_lesson(
                            root,
                            self.catalog.lesson_roots(),
                            &editor.lesson,
                        )
                        .map_err(|e| localization::lesson_write_error(&e))
                    }
                } else {
                    editor.error = localization::tr("lesson.user_folder_missing");
                    self.lesson_editor = Some(editor);
                    return;
                };
                match result {
                    Ok(_) => {
                        let language = ContentLanguage::parse(&editor.lesson.language)
                            .expect("validated language");
                        if let Ok(Some(database)) = self.users.database() {
                            match database.list_lessons() {
                                Ok(lessons) => self.catalog.set_stored_lessons(lessons),
                                Err(error) => {
                                    self.profile_error = localized_error(
                                        "lessons.load_error",
                                        localization::storage_error(&error),
                                    )
                                }
                            }
                        } else {
                            self.catalog.refresh_lessons();
                        }
                        self.content_language = language;
                        if let Err(error) = self
                            .users
                            .set_content_language(language.code())
                            .and_then(|()| self.users.set_selected_lesson(&editor.lesson.id))
                        {
                            self.profile_error = error.to_string();
                        }
                        self.selected_mode = TrainingMode::Lessons;
                        self.persist_training_selection();
                        self.selected_lessons[language.index()] = Some(editor.lesson.id.clone());
                        self.session = None;
                        self.last_result = None;
                        open = false;
                    }
                    Err(error) => editor.error = localized_error("lesson.save_error", error),
                }
            }
            if open {
                self.lesson_editor = Some(editor);
            }
        }
        if let Some(mut editor) = self.phrase_editor.take() {
            let mut open = true;
            if editor.show(ctx, &mut open) {
                let phrases = editor.parsed_phrases();
                match self.catalog.add_user_phrases(self.language(), &phrases) {
                    Ok(_) => {
                        self.session = None;
                        self.last_result = None;
                        open = false;
                    }
                    Err(error) => editor.error = localized_error("phrases.save_error", error),
                }
            }
            if open {
                self.phrase_editor = Some(editor);
            }
        }
    }

    fn import_profile_from(&mut self, path: &std::path::Path) -> Result<(), String> {
        if !self.save_before_switch() || !self.flush_window_placement() {
            return Err(self.profile_error.clone());
        }
        let (profile, scales) = storage_transfer::import_profile_json_with_window_scales(path)
            .map_err(|e| e.to_string())?;
        let value = serde_json::to_value(profile).map_err(|e| e.to_string())?;
        let mut profile: user_store::Profile =
            serde_json::from_value(value).map_err(|e| e.to_string())?;
        profile.window_scales = scales.clone();
        self.users
            .import_profile(profile)
            .map_err(|e| e.to_string())?;
        for (id, scale) in scales {
            self.users
                .set_window_scale(&id, scale)
                .map_err(|e| e.to_string())?;
        }
        self.session = None;
        self.last_result = None;
        self.result_open = false;
        self.sync_profile_language();
        self.sync_profile_training();
        self.restore_external_text();
        self.profile_error.clear();
        self.profile_management_target = self.users.active_profile_id().to_owned();
        self.profile_name_input.clear();
        Ok(())
    }

    fn poll_legacy_media_commit(&mut self, ctx: &egui::Context) {
        if !self.legacy_import_view.open
            && let Some((cancelled, _)) = &self.media_commit
        {
            cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let Some((_, receiver)) = self.media_commit.as_ref() else {
            return;
        };
        match receiver.try_recv() {
            Ok(report) => {
                self.media_commit = None;
                self.legacy_import_view.loading = false;
                self.legacy_import_view.committing = false;
                let mut imported = 0usize;
                let mut skipped = 0usize;
                let mut failed = 0usize;
                let mut refresh_audio = false;
                let mut refresh_background = false;
                let mut lines = Vec::new();
                for entry in &report.entries {
                    match &entry.outcome {
                        Ok(legacy_media::ImportOutcome::Imported(_)) => {
                            imported += 1;
                            refresh_audio |= entry.kind != legacy_media::MediaKind::Background;
                            refresh_background |= entry.kind == legacy_media::MediaKind::Background;
                        }
                        Ok(legacy_media::ImportOutcome::Skipped) => {
                            skipped += 1;
                            refresh_audio |= entry.kind != legacy_media::MediaKind::Background;
                            refresh_background |= entry.kind == legacy_media::MediaKind::Background;
                            lines.push(localization::format(
                                "stamina_media.skipped",
                                &FormatArgs::new().insert("path", entry.source.display()),
                            ));
                        }
                        Err(error) => {
                            failed += 1;
                            let reason = if error.kind == std::io::ErrorKind::InvalidData {
                                localization::tr("stamina_media.source_invalid")
                            } else {
                                error.message.clone()
                            };
                            lines.push(localization::format(
                                "stamina_media.error",
                                &FormatArgs::new()
                                    .insert("path", entry.source.display())
                                    .insert("error", reason),
                            ));
                        }
                    }
                }
                lines.push(localization::format(
                    "stamina_media.summary",
                    &FormatArgs::new()
                        .insert("imported", imported)
                        .insert("skipped", skipped)
                        .insert("failed", failed),
                ));
                if report.cancelled {
                    lines.push(localization::tr("stamina_media.cancelled_partial"));
                }
                if refresh_audio {
                    self.refresh_audio_counts();
                    if !self.audio_error.is_empty() {
                        lines.push(self.audio_error.clone());
                    }
                }
                if refresh_background {
                    self.background_files =
                        background::images_in(&self.legacy_media_background_directory());
                }
                if !lines.is_empty() {
                    if !self.legacy_import_view.result.is_empty() {
                        self.legacy_import_view.result.push('\n');
                    }
                    self.legacy_import_view.result.push_str(&lines.join("\n"));
                }
                ctx.request_repaint();
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(30))
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.media_commit = None;
                self.legacy_import_view.loading = false;
                self.legacy_import_view.committing = false;
                self.legacy_import_view
                    .result
                    .push_str(&localization::tr("stamina_media.worker_failed"));
            }
        }
    }

    fn poll_legacy_media_scan(&mut self, ctx: &egui::Context) {
        let current_path = self.legacy_import_view.directory.clone();
        let current_encoding = self.legacy_import_view.encoding;
        if !self.legacy_import_view.open {
            if self.media_scan.is_some() {
                self.media_scan_generation = self.media_scan_generation.wrapping_add(1);
                if let Some((_, _, _, cancelled, _)) = &self.media_scan {
                    cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                self.media_scan = None;
                if !self.legacy_import_view.committing {
                    self.legacy_import_view.loading = false;
                }
            }
            return;
        }
        let Some((generation, path, encoding, cancelled, receiver)) = self.media_scan.as_ref()
        else {
            return;
        };
        let generation = *generation;
        let path = path.clone();
        let encoding = *encoding;
        let received = receiver.try_recv();
        if !legacy_import_view::scan_result_is_current(
            self.legacy_import_view.open,
            generation,
            self.media_scan_generation,
            &path,
            current_path.as_deref(),
            encoding,
            current_encoding,
        ) {
            cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
            self.media_scan = None;
            self.legacy_import_view.loading = false;
            return;
        }
        match received {
            Ok(result) => {
                self.media_scan = None;
                self.legacy_import_view.loading = false;
                if !legacy_import_view::scan_result_is_current(
                    self.legacy_import_view.open,
                    generation,
                    self.media_scan_generation,
                    &path,
                    self.legacy_import_view.directory.as_deref(),
                    encoding,
                    self.legacy_import_view.encoding,
                ) {
                    return;
                }
                match result {
                    Ok(preview) => {
                        self.legacy_import_view.media = preview
                            .files
                            .iter()
                            .map(|file| {
                                let dest = self
                                    .legacy_media_destination(file.kind)
                                    .join(file.destination_name());
                                let conflict = dest.exists();
                                legacy_import_view::MediaItem {
                                    kind: file.kind,
                                    item: legacy_import_view::ImportItem {
                                        label: file
                                            .source
                                            .file_name()
                                            .unwrap_or_default()
                                            .to_string_lossy()
                                            .into_owned(),
                                        details: localization::format(
                                            "stamina_media.size",
                                            &FormatArgs::new().insert("size", file.size),
                                        ) + &if conflict {
                                            localization::tr("stamina_import.name_conflict")
                                        } else {
                                            String::new()
                                        },
                                        selected: true,
                                    },
                                }
                            })
                            .collect();
                        for issue in &preview.issues {
                            let key = match issue.reason {
                                legacy_media::MediaIssueReason::Read => "stamina_import.read_error",
                                legacy_media::MediaIssueReason::Invalid => "stamina_media.invalid",
                                legacy_media::MediaIssueReason::Unsupported => {
                                    "stamina_media.unsupported"
                                }
                                legacy_media::MediaIssueReason::SymbolicLink => {
                                    "stamina_media.symlink"
                                }
                                legacy_media::MediaIssueReason::NotDirectory => {
                                    "stamina_media.not_directory"
                                }
                            };
                            self.legacy_import_view.notices.push(localization::format(
                                "stamina_media.issue",
                                &FormatArgs::new()
                                    .insert("path", issue.path.display())
                                    .insert("error", localization::tr(key)),
                            ));
                        }
                        self.legacy_media_preview = Some(preview);
                    }
                    Err(error) => {
                        let reason = if error.kind() == std::io::ErrorKind::InvalidData {
                            localization::tr("stamina_media.invalid")
                        } else {
                            error.to_string()
                        };
                        self.legacy_import_view.notices.push(localization::format(
                            "stamina_media.issue",
                            &FormatArgs::new()
                                .insert("path", path.display())
                                .insert("error", reason),
                        ));
                    }
                }
                ctx.request_repaint();
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(30))
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.media_scan = None;
                self.legacy_import_view.loading = false;
            }
        }
    }

    fn show_stamina_import(&mut self, ctx: &egui::Context) {
        use legacy_import_view::{Action, Conflict, Encoding, ImportItem};
        let action = self.legacy_import_view.show(ctx);
        match action {
            Action::None => {}
            Action::ChooseDirectory => {
                if let Some(path) = rfd::FileDialog::new().pick_folder() {
                    self.legacy_import_view.clear_preview();
                    self.legacy_import_preview = None;
                    self.legacy_media_preview = None;
                    self.legacy_import_view.directory = Some(path);
                }
            }
            Action::Inspect => {
                let Some(path) = self.legacy_import_view.directory.clone() else {
                    return;
                };
                self.legacy_import_view.clear_preview();
                self.legacy_import_preview = None;
                self.legacy_media_preview = None;
                self.legacy_import_view.inspected = true;
                self.media_scan_generation = self.media_scan_generation.wrapping_add(1);
                let generation = self.media_scan_generation;
                self.legacy_import_view.loading = true;
                if let Some((_, _, _, cancelled, _)) = &self.media_scan {
                    cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                let cancellation = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let worker_cancellation = std::sync::Arc::clone(&cancellation);
                let (sender, receiver) = std::sync::mpsc::channel();
                let scan_path = path.clone();
                std::thread::spawn(move || {
                    let _ = sender.send(legacy_media::inspect_cancellable(
                        &scan_path,
                        &worker_cancellation,
                    ));
                });
                self.media_scan = Some((
                    generation,
                    path.clone(),
                    self.legacy_import_view.encoding,
                    cancellation,
                    receiver,
                ));
                ctx.request_repaint();
                let encoding = match self.legacy_import_view.encoding {
                    Some(Encoding::Windows1251) => {
                        stamina_data::legacy_content::Encoding::Windows1251
                    }
                    Some(Encoding::Utf8) => stamina_data::legacy_content::Encoding::Utf8,
                    None => return,
                };
                match legacy_import::inspect(&path, encoding) {
                    Ok(preview) => {
                        self.legacy_import_view.files = preview
                            .content
                            .files
                            .iter()
                            .map(|file| {
                                let (kind, count, skipped) = match &file.content {
                                    stamina_data::legacy_content::Content::Lessons(lessons) => {
                                        let mut count = 0;
                                        let mut skipped = 0;
                                        for lesson in lessons {
                                            let has_text = lesson
                                                .text
                                                .as_deref()
                                                .is_some_and(|text| !text.trim().is_empty());
                                            if lesson.kind != ' '
                                                && !(lesson.kind == '>' && has_text)
                                            {
                                                continue;
                                            }
                                            if lesson.name.trim().is_empty() || !has_text {
                                                skipped += 1;
                                            } else {
                                                count += 1;
                                            }
                                        }
                                        (
                                            localization::tr("stamina_import.lesson_file"),
                                            count,
                                            skipped,
                                        )
                                    }
                                    stamina_data::legacy_content::Content::Phrases(phrases) => {
                                        let extracted = stamina_data::legacy_phrases::parse_caps(
                                            &preview.layouts_text,
                                            &file.extension,
                                        )
                                        .map(|caps| {
                                            stamina_data::legacy_phrases::extract(
                                                &phrases.raw,
                                                &caps,
                                            )
                                        })
                                        .unwrap_or_default();
                                        (
                                            localization::tr("stamina_import.phrase_file"),
                                            extracted.phrases.len(),
                                            extracted.skipped,
                                        )
                                    }
                                };
                                ImportItem {
                                    label: format!(
                                        "{} — {}",
                                        file.path.file_name().unwrap_or_default().to_string_lossy(),
                                        kind
                                    ),
                                    details: localization::format(
                                        "stamina_import.file_details",
                                        &FormatArgs::new()
                                            .count(count as i64)
                                            .insert("layouts", file.layouts.join(", ")),
                                    ) + &if skipped > 0 {
                                        localization::format(
                                            "stamina_import.empty_lines",
                                            &FormatArgs::new().count(skipped as i64),
                                        )
                                    } else {
                                        String::new()
                                    } + &if matches!(
                                        &file.content,
                                        stamina_data::legacy_content::Content::Lessons(_)
                                    ) && legacy_import::lesson_name_conflict(
                                        &self.users,
                                        file,
                                    ) {
                                        localization::tr("stamina_import.name_conflict")
                                    } else {
                                        String::new()
                                    },
                                    selected: true,
                                }
                            })
                            .collect();
                        for file in &preview.content.files {
                            if let stamina_data::legacy_content::Content::Phrases(phrases) =
                                &file.content
                            {
                                if stamina_data::legacy_phrases::parse_caps(
                                    &preview.layouts_text,
                                    &file.extension,
                                )
                                .is_none()
                                {
                                    self.legacy_import_view.notices.push(localization::format(
                                        "stamina_import.no_caps",
                                        &FormatArgs::new().insert("path", file.path.display()),
                                    ));
                                }
                                if phrases.raw.contains('\0') {
                                    self.legacy_import_view.notices.push(localization::format(
                                        "stamina_import.nul_data",
                                        &FormatArgs::new().insert("path", file.path.display()),
                                    ));
                                }
                            }
                        }
                        self.legacy_import_view.profiles = preview
                            .profiles
                            .iter()
                            .map(|profile| {
                                let conflict = self.users.profiles().iter().any(|existing| {
                                    existing.name.to_lowercase()
                                        == profile.name.trim().to_lowercase()
                                });
                                let count: usize =
                                    profile.progress.iter().map(|file| file.records.len()).sum();
                                let suffix = if conflict {
                                    localization::tr("stamina_import.name_conflict")
                                } else {
                                    String::new()
                                };
                                ImportItem {
                                    label: profile.name.clone(),
                                    details: localization::format(
                                        "stamina_import.profile_details",
                                        &FormatArgs::new().count(count as i64),
                                    ) + &suffix,
                                    selected: true,
                                }
                            })
                            .collect();
                        for issue in &preview.content.issues {
                            let reason = match &issue.kind {
                                stamina_data::legacy_content::IssueKind::Read(_) => {
                                    localization::tr("stamina_import.read_error")
                                }
                                stamina_data::legacy_content::IssueKind::InvalidEncoding => {
                                    localization::tr("stamina_import.invalid_encoding")
                                }
                                stamina_data::legacy_content::IssueKind::InvalidLessons => {
                                    localization::tr("stamina_import.invalid_lessons")
                                }
                            };
                            self.legacy_import_view
                                .notices
                                .push(format!("{}: {reason}", issue.path.display()));
                        }
                        for profile in &preview.profiles {
                            for issue in &profile.issues {
                                use stamina_data::legacy_profiles::IssueKind;
                                let reason = match &issue.kind {
                                    IssueKind::Read(_) => {
                                        localization::tr("stamina_import.read_error")
                                    }
                                    IssueKind::InvalidEncoding => {
                                        localization::tr("stamina_import.invalid_encoding")
                                    }
                                    IssueKind::InvalidOptions => {
                                        localization::tr("stamina_import.invalid_options")
                                    }
                                    IssueKind::InvalidProgressLine(line) => localization::format(
                                        "stamina_import.invalid_progress",
                                        &FormatArgs::new().insert("line", line),
                                    ),
                                    IssueKind::UnsupportedProgress => {
                                        localization::tr("stamina_import.unsupported_progress")
                                    }
                                };
                                self.legacy_import_view
                                    .notices
                                    .push(format!("{}: {reason}", issue.path.display()));
                            }
                        }
                        self.legacy_import_view.inspected = true;
                        self.legacy_import_preview = Some(preview);
                    }
                    Err(error) => self.legacy_import_view.notices.push(error),
                }
            }
            Action::Import => {
                let Some(root) = self.legacy_import_view.directory.clone() else {
                    return;
                };
                let files: Vec<usize> = self
                    .legacy_import_view
                    .files
                    .iter()
                    .enumerate()
                    .filter_map(|(index, item)| item.selected.then_some(index))
                    .collect();
                let profiles: Vec<usize> = self
                    .legacy_import_view
                    .profiles
                    .iter()
                    .enumerate()
                    .filter_map(|(index, item)| item.selected.then_some(index))
                    .collect();
                let media: Vec<legacy_media::MediaItem> = self
                    .legacy_import_view
                    .media
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| entry.item.selected)
                    .filter_map(|(index, _)| {
                        self.legacy_media_preview
                            .as_ref()?
                            .files
                            .get(index)
                            .cloned()
                    })
                    .collect();
                let data_selected = !files.is_empty() || !profiles.is_empty();
                if data_selected
                    && let Err(error) =
                        legacy_import::check_destination(&self.users, &self.catalog, &root)
                {
                    self.legacy_import_view.error = error;
                    return;
                }
                if !media.is_empty() {
                    let mut destinations: Vec<PathBuf> = media
                        .iter()
                        .map(|file| self.legacy_media_destination(file.kind))
                        .collect();
                    if media
                        .iter()
                        .any(|file| file.kind != legacy_media::MediaKind::Background)
                    {
                        let audio = self.audio_resource_paths();
                        destinations.extend([audio.music(), audio.sounds()]);
                    }
                    let paths: Vec<&std::path::Path> =
                        destinations.iter().map(PathBuf::as_path).collect();
                    if let Err(error) = legacy_media::check_destinations(&root, &paths) {
                        let reason = if error.kind() == std::io::ErrorKind::InvalidData {
                            localization::tr("stamina_media.destination_invalid")
                        } else {
                            error.to_string()
                        };
                        self.legacy_import_view.error =
                            localized_error("stamina_media.preflight_error", reason);
                        return;
                    }
                }
                let mut reports = Vec::new();
                if data_selected {
                    if !self.save_before_switch() || !self.flush_window_placement() {
                        self.legacy_import_view.error = self.profile_error.clone();
                        return;
                    }
                    let Some(preview) = self.legacy_import_preview.as_ref() else {
                        return;
                    };
                    let encoding = match self.legacy_import_view.encoding {
                        Some(Encoding::Windows1251) => {
                            stamina_data::legacy_content::Encoding::Windows1251
                        }
                        Some(Encoding::Utf8) => stamina_data::legacy_content::Encoding::Utf8,
                        None => return,
                    };
                    match legacy_import::commit(
                        &mut self.users,
                        &mut self.catalog,
                        preview,
                        &root,
                        encoding,
                        legacy_import::Selection {
                            files: &files,
                            profiles: &profiles,
                            copy_conflicts: self.legacy_import_view.conflict == Conflict::Copy,
                        },
                    ) {
                        Ok(report) => reports.push(report),
                        Err(error) => {
                            self.legacy_import_view.error = error;
                            return;
                        }
                    }
                    self.session = None;
                    self.last_result = None;
                    self.result_open = false;
                    if let Ok(Some(database)) = self.users.database()
                        && let Ok(lessons) = database.list_lessons()
                    {
                        self.catalog.set_stored_lessons(lessons);
                    }
                }
                if !media.is_empty() {
                    let conflict = match self.legacy_import_view.conflict {
                        Conflict::Skip => legacy_media::Conflict::Skip,
                        Conflict::Copy => legacy_media::Conflict::Copy,
                    };
                    let work: Vec<_> = media
                        .into_iter()
                        .map(|file| {
                            let destination = self.legacy_media_destination(file.kind);
                            (file, destination)
                        })
                        .collect();
                    let (sender, receiver) = std::sync::mpsc::channel();
                    let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let worker_cancelled = std::sync::Arc::clone(&cancelled);
                    std::thread::spawn(move || {
                        let report = legacy_media::import_batch_cancellable(
                            &root,
                            &work,
                            conflict,
                            &worker_cancelled,
                        );
                        let _ = sender.send(report);
                    });
                    self.legacy_import_view.error.clear();
                    self.legacy_import_view.result = reports.join("\n");
                    self.legacy_import_view.loading = true;
                    self.legacy_import_view.committing = true;
                    self.media_commit = Some((cancelled, receiver));
                    ctx.request_repaint();
                    return;
                }
                self.legacy_import_view.error.clear();
                self.legacy_import_view.result = reports.join("\n");
            }
        }
    }

    #[cfg(test)]
    fn export_profile_to(&self, path: &std::path::Path) -> Result<(), String> {
        self.export_profile_id_to(self.users.active_profile_id(), path)
    }

    fn export_profile_id_to(&self, id: &str, path: &std::path::Path) -> Result<(), String> {
        let profile = self
            .users
            .profiles()
            .iter()
            .find(|profile| profile.id == id)
            .ok_or_else(|| localization::tr("profile.unselected"))?;
        let scales = [MAIN_WINDOW, KEYBOARD_WINDOW, HANDS_WINDOW]
            .into_iter()
            .map(|window_id| {
                self.users
                    .profile_window_scale(id, window_id)
                    .map(|scale| (window_id.to_owned(), scale))
                    .map_err(|error| error.to_string())
            })
            .collect::<Result<Vec<_>, _>>()?;
        let value = serde_json::to_value(profile).map_err(|e| e.to_string())?;
        let profile: stamina_data::storage::Profile =
            serde_json::from_value(value).map_err(|e| e.to_string())?;
        let mut export_scales = std::collections::BTreeMap::new();
        for (id, scale) in scales {
            if scale != 1.0 {
                export_scales.insert(id, scale);
            }
        }
        storage_transfer::export_profile_json_with_window_scales(&profile, &export_scales, path)
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn delete_profile(&mut self, id: &str) -> std::io::Result<()> {
        let was_active = id == self.users.active_profile_id();
        self.users.delete(id)?;
        if was_active {
            self.session = None;
            self.last_result = None;
            self.result_open = false;
            self.sync_profile_language();
            self.sync_profile_training();
            self.restore_external_text();
        }
        self.profile_management_target = self.users.active_profile_id().to_owned();
        self.profile_name_input.clear();
        Ok(())
    }

    fn restore_backup_from(&mut self, path: &std::path::Path) -> Result<PathBuf, String> {
        if !self.flush_window_placement() {
            return Err(self.profile_error.clone());
        }
        let safety = self.users.restore_backup(path).map_err(|e| e.to_string())?;
        self.sound_effects = None;
        self.sound_profile_id.clear();
        self.music_profile_id.clear();
        self.window_placement = None;
        self.scale_profile_id.clear();
        self.sync_profile_language();
        self.sync_profile_training();
        self.session = None;
        self.last_result = None;
        self.result_open = false;
        self.restore_external_text();
        let database = self
            .users
            .database()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| localization::tr("database.unavailable"))?;
        let lessons = database
            .list_lessons()
            .map_err(|e| localization::storage_error(&e))?;
        let mut groups = std::collections::HashMap::new();
        for (lesson, _) in &lessons {
            if let Some(group) = database
                .get_app_setting(&format!("lesson_group:{}", lesson.id))
                .map_err(|e| localization::storage_error(&e))?
            {
                groups.insert(lesson.id.clone(), group);
            }
        }
        self.catalog.set_lesson_groups(groups);
        self.catalog.set_stored_lessons(lessons);
        self.show_keyboard = database
            .get_app_setting("show_keyboard")
            .map_err(|e| localization::storage_error(&e))?
            .is_none_or(|value| value != "false");
        Ok(safety)
    }

    fn show_profiles(&mut self, ctx: &egui::Context) {
        let mut open = self.profiles_open;
        let mut switched = false;
        let mut management_requested = false;
        egui::Window::new(localization::tr("users"))
            .open(&mut open)
            .default_width(420.0)
            .show(ctx, |ui| {
                crate::ui_style::apply(ui);
                egui::ScrollArea::vertical()
                    .id_salt("show_profiles_content")
                    .show(ui, |ui| {
                        let profiles: Vec<_> = self
                            .users
                            .profiles()
                            .iter()
                            .map(|profile| (profile.id.clone(), profile.name.clone()))
                            .collect();
                        egui::ScrollArea::vertical()
                            .max_height(280.0)
                            .show(ui, |ui| {
                                for (id, name) in profiles {
                                    let current = self.users.active_profile_id() == id;
                                    let label = if current {
                                        format!(
                                            "{name}{}",
                                            localization::tr("profile.active_marker")
                                        )
                                    } else {
                                        name
                                    };
                                    if ui.selectable_label(current, label).clicked() && !current {
                                        if !self.save_before_switch()
                                            || !self.flush_window_placement()
                                        {
                                            return;
                                        }
                                        match self.users.select(&id) {
                                            Ok(()) => {
                                                self.session = None;
                                                self.last_result = None;
                                                self.result_open = false;
                                                self.profile_error.clear();
                                                self.sync_profile_language();
                                                self.sync_profile_training();
                                                self.restore_external_text();
                                                switched = true;
                                            }
                                            Err(error) => self.profile_error = error.to_string(),
                                        }
                                    }
                                }
                            });
                        ui.separator();
                        ui.horizontal_wrapped(|ui| {
                            if ui.button(localization::tr("profile.manage")).clicked() {
                                management_requested = true;
                            }
                            ui.label(localization::format(
                                "profile.active",
                                &FormatArgs::new().insert("name", self.users.active_name()),
                            ));
                        });
                        if !self.profile_error.is_empty() {
                            ui.colored_label(ui.visuals().error_fg_color, &self.profile_error);
                        }
                    });
            });
        self.profiles_open = open;
        if management_requested {
            self.profile_management_open = true;
            self.profile_management_target = self.users.active_profile_id().to_owned();
            self.profiles_open = false;
        }
        if switched {
            self.profiles_open = false;
        }

        if self.profile_management_open {
            let mut management_open = self.profile_management_open;
            let mut return_to_chooser = false;
            egui::Window::new(localization::tr("profile.management"))
                .open(&mut management_open)
                .default_width(440.0)
                .show(ctx, |ui| {
                    crate::ui_style::apply(ui);
                    egui::ScrollArea::vertical()
                        .id_salt("profile_management_content")
                        .show(ui, |ui| {
                            let target_name = self
                                .users
                                .profiles()
                                .iter()
                                .find(|p| p.id == self.profile_management_target)
                                .map_or("", |p| p.name.as_str());
                            ui.label(localization::format(
                                "profile.target",
                                &FormatArgs::new().insert("name", target_name),
                            ));
                            egui::ScrollArea::vertical()
                                .max_height(180.0)
                                .show(ui, |ui| {
                                    for profile in self.users.profiles() {
                                        let selected = profile.id == self.profile_management_target;
                                        let mut label = profile.name.clone();
                                        if profile.id == self.users.active_profile_id() {
                                            label.push_str(&localization::tr(
                                                "profile.active_marker",
                                            ));
                                        }
                                        if selected {
                                            label.push_str(&localization::tr(
                                                "profile.selected_marker",
                                            ));
                                        }
                                        if ui.selectable_label(selected, label).clicked() {
                                            self.profile_management_target = profile.id.clone();
                                            self.profile_name_input = profile.name.clone();
                                            self.profile_error.clear();
                                        }
                                    }
                                });
                            ui.horizontal_wrapped(|ui| {
                                if ui.button(localization::tr("profile-import")).clicked()
                                    && let Some(path) = rfd::FileDialog::new()
                                        .add_filter("JSON", &["json"])
                                        .pick_file()
                                    && let Err(error) = self.import_profile_from(&path)
                                {
                                    self.profile_error =
                                        localized_error("profile.import_error", error);
                                }
                                if ui.button(localization::tr("profile-export")).clicked()
                                    && let Some(path) = rfd::FileDialog::new()
                                        .add_filter("JSON", &["json"])
                                        .set_file_name("profile.json")
                                        .save_file()
                                    && let Err(error) = self.export_profile_id_to(
                                        &self.profile_management_target,
                                        &path,
                                    )
                                {
                                    self.profile_error =
                                        localized_error("profile.export_error", error);
                                }
                            });
                            ui.separator();
                            ui.label(localization::tr("profile-name"));
                            ui.text_edit_singleline(&mut self.profile_name_input);
                            ui.horizontal_wrapped(|ui| {
                                if ui.button(localization::tr("create")).clicked() {
                                    if !self.save_before_switch() || !self.flush_window_placement()
                                    {
                                        return;
                                    }
                                    match self.users.create(&self.profile_name_input) {
                                        Ok(_) => {
                                            self.profile_name_input.clear();
                                            self.profile_error.clear();
                                            self.profile_management_target =
                                                self.users.active_profile_id().to_owned();
                                            self.session = None;
                                            self.sync_profile_language();
                                            self.sync_profile_training();
                                            self.restore_external_text();
                                        }
                                        Err(error) => self.profile_error = error.to_string(),
                                    }
                                }
                                if ui.button(localization::tr("rename")).clicked() {
                                    let id = self.profile_management_target.clone();
                                    match self.users.rename(&id, &self.profile_name_input) {
                                        Ok(()) => {
                                            self.profile_name_input.clear();
                                            self.profile_error.clear();
                                        }
                                        Err(error) => self.profile_error = error.to_string(),
                                    }
                                }
                                if ui
                                    .add_enabled(
                                        self.users.profiles().len() > 1,
                                        egui::Button::new(localization::tr(
                                            if self.profile_management_target
                                                == self.users.active_profile_id()
                                            {
                                                "profile.delete_active"
                                            } else {
                                                "profile.delete_selected"
                                            },
                                        )),
                                    )
                                    .clicked()
                                    && let Some(profile) = self
                                        .users
                                        .profiles()
                                        .iter()
                                        .find(|p| p.id == self.profile_management_target)
                                {
                                    self.profile_error.clear();
                                    self.profile_delete_confirmation =
                                        Some((profile.id.clone(), profile.name.clone()));
                                }
                            });
                            if ui.button(localization::tr("profile.back")).clicked() {
                                return_to_chooser = true;
                            }
                            if !self.profile_error.is_empty() {
                                ui.colored_label(ui.visuals().error_fg_color, &self.profile_error);
                            }
                        });
                });
            self.profile_management_open = management_open && !return_to_chooser;
            if return_to_chooser || !management_open {
                self.profiles_open = true;
            }
        }
        if let Some((id, name)) = self.profile_delete_confirmation.clone() {
            #[allow(deprecated)]
            let modal = egui::Modal::new(egui::Id::new("profile-delete-confirmation"));
            modal.show(ctx, |ui| {
                crate::ui_style::apply(ui);
                ui.heading(localization::tr("profile.delete_title"));
                ui.label(localization::format(
                    "profile.delete_warning",
                    &FormatArgs::new().insert("name", &name),
                ));
                if !self.profile_error.is_empty() {
                    ui.colored_label(egui::Color32::RED, &self.profile_error);
                }
                ui.horizontal(|ui| {
                    if ui.button(localization::tr("cancel")).clicked() {
                        self.profile_delete_confirmation = None;
                    }
                    if ui
                        .button(localization::tr("profile.delete_confirm"))
                        .clicked()
                    {
                        if self.flush_window_placement() {
                            match self.delete_profile(&id) {
                                Ok(()) => {
                                    self.profile_error.clear();
                                }
                                Err(error) => self.profile_error = error.to_string(),
                            }
                        }
                        if self.profile_error.is_empty() {
                            self.profile_delete_confirmation = None;
                        }
                    }
                });
            });
        }
    }
}

impl StaminatorApp {
    fn apply_scale_actions(&mut self, id: &str, actions: Vec<scaling::ScaleAction>) {
        if actions.is_empty() {
            return;
        }
        match self.users.window_scale(id) {
            Ok(mut scale) => {
                for action in actions {
                    scale = scaling::apply_action(scale, action);
                }
                if let Err(error) = self.users.set_window_scale(id, scale) {
                    self.profile_error = localized_error("settings.save_error", error);
                } else if self.scale_profile_id == self.users.active_profile_id() {
                    let index = if id == MAIN_WINDOW {
                        0
                    } else if id == KEYBOARD_WINDOW {
                        1
                    } else {
                        2
                    };
                    self.window_scales[index] = scale;
                }
            }
            Err(error) => self.profile_error = localized_error("settings.load_error", error),
        }
    }

    fn draw(&mut self, root: &mut egui::Ui) {
        root.ctx()
            .options_mut(|options| options.zoom_with_keyboard = false);
        if self.scale_profile_id != self.users.active_profile_id() {
            self.scale_profile_id = self.users.active_profile_id().to_owned();
            self.window_scales = [MAIN_WINDOW, KEYBOARD_WINDOW, HANDS_WINDOW]
                .map(|id| self.users.window_scale(id).unwrap_or(1.0));
        }
        if self.keyboard_manager.sync(&mut self.users) {
            self.last_keyboard_state = None;
            self.last_hands_state = None;
        }
        self.apply_scale_actions(MAIN_WINDOW, take_scale_actions(root.ctx()));
        for (id, queue) in [
            (KEYBOARD_WINDOW, Arc::clone(&self.keyboard_input)),
            (HANDS_WINDOW, Arc::clone(&self.hands_input)),
        ] {
            let actions = std::mem::take(
                &mut queue
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .scale_actions,
            );
            if !actions.is_empty() {
                root.ctx()
                    .request_repaint_of(egui::ViewportId::from_hash_of(if id == KEYBOARD_WINDOW {
                        "keyboard-window"
                    } else {
                        "hands-window"
                    }));
            }
            self.apply_scale_actions(id, actions);
        }
        let [main_scale, keyboard_scale, hands_scale] = self.window_scales;
        localization::set_language(
            self.users
                .active_profile()
                .map_or("RU", |p| p.interface_language.as_str()),
        );
        let mut events = root.ctx().input(|input| input.events.clone());
        events.extend(self.take_keyboard_input());
        let (hand_events, hand_close) = {
            let mut queue = self
                .hands_input
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                std::mem::take(&mut queue.events),
                std::mem::take(&mut queue.close_requested),
            )
        };
        events.extend(hand_events);
        if hand_close && self.show_hands {
            if let Some(state) = &mut self.window_placement
                && let Some((info, size)) = self
                    .hands_input
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .viewport
                    .as_ref()
            {
                sample_window(&mut state.hands, info, *size, root.ctx().zoom_factor());
            }
            self.show_hands = false;
            self.persist_hands_setting();
        }
        self.handle_input_events(root.ctx(), events);
        let now = self.now_ms();
        let snapshot = self.session.as_ref().map(|s| s.snapshot(now));
        let active = snapshot.as_ref().is_some_and(|s| {
            matches!(
                s.state,
                SessionState::Ready | SessionState::Running | SessionState::Paused
            )
        }) || self.result_open;
        let position = self.session.as_ref().map_or(0, Session::retained_position);
        let elapsed = snapshot.as_ref().map_or(0, |s| s.elapsed_ms);
        let next_char = if snapshot
            .as_ref()
            .is_some_and(|s| matches!(s.state, SessionState::Ready | SessionState::Running))
        {
            self.session_text.chars().nth(position)
        } else {
            None
        };
        let stats = self
            .session
            .as_ref()
            .map(|s| s.stats_at(now))
            .or(self.last_result.clone());
        let current_label = self.current_label();
        let current_index = if self.content_mode() {
            self.current_index()
        } else {
            0
        };
        let content_count = if self.content_mode() {
            self.items().len()
        } else {
            1
        };

        egui::Panel::top("menu").show(root, |ui| {
            egui::MenuBar::new().ui(ui, |ui| {
                if ui
                    .button(localization::tr(if active { "stop" } else { "start" }))
                    .clicked()
                {
                    if active {
                        self.stop();
                    } else {
                        self.start();
                    }
                }
                ui.menu_button(localization::tr("mode"), |ui| {
                    ui.add_enabled_ui(!active, |ui| {
                        for mode in TrainingMode::ALL {
                            if matches!(mode, TrainingMode::Phrases | TrainingMode::Letters)
                                && self.catalog.phrases(self.language()).is_empty()
                            {
                                continue;
                            }
                            if ui
                                .add(
                                    egui::Button::new(localization::tr(mode.key()))
                                        .selected(self.selected_mode == mode),
                                )
                                .clicked()
                            {
                                if !self.save_before_switch() {
                                    return;
                                }
                                self.selected_mode = mode;
                                self.persist_training_selection();
                                self.session = None;
                                self.last_result = None;
                                self.result_open = false;
                                self.chooser_open = false;
                                if mode == TrainingMode::ExternalText
                                    && self.external_text.is_empty()
                                {
                                    self.choose_external_text();
                                }
                                ui.close();
                            }
                        }
                        if self.catalog.phrases(self.language()).is_empty() {
                            ui.label(localization::tr("mode.empty_phrases"));
                        }
                        ui.separator();
                        ui.menu_button(localization::tr("content-language"), |ui| {
                            for language in ContentLanguage::ALL {
                                if ui
                                    .selectable_label(
                                        self.content_language == language,
                                        localization::visual_text(language.name()),
                                    )
                                    .clicked()
                                {
                                    if !self.save_before_switch() {
                                        return;
                                    }
                                    match self.users.set_content_language(language.code()) {
                                        Ok(()) => {
                                            self.content_language = language;
                                            if matches!(
                                                self.selected_mode,
                                                TrainingMode::Phrases | TrainingMode::Letters
                                            ) && self.catalog.phrases(language).is_empty()
                                            {
                                                self.selected_mode = TrainingMode::Lessons;
                                                self.persist_training_selection();
                                            }
                                            self.chooser_preview = None;
                                            self.session = None;
                                            self.last_result = None;
                                            self.result_open = false;
                                        }
                                        Err(error) => self.profile_error = error.to_string(),
                                    }
                                    ui.close();
                                }
                            }
                        });
                        ui.menu_button(localization::tr("layout"), |ui| {
                            let russian = ui
                                .selectable_label(
                                    !self.english_layout,
                                    localization::tr("layout.russian"),
                                )
                                .clicked();
                            let english = ui
                                .selectable_label(self.english_layout, "English")
                                .clicked();
                            if russian || english {
                                if !self.save_before_switch() {
                                    return;
                                }
                                self.english_layout = english;
                                self.persist_training_selection();
                                self.session = None;
                                self.last_result = None;
                                self.result_open = false;
                                ui.close();
                            }
                        });
                    });
                });
                if self.content_mode() {
                    if ui
                        .add_enabled(!active, egui::Button::new(localization::tr("exercise")))
                        .clicked()
                    {
                        self.chooser_open = true;
                        self.chooser_filter.clear();
                        self.chooser_preview = None;
                    }
                } else {
                    ui.menu_button(localization::tr("exercise"), |ui| {
                        ui.add_enabled_ui(!active, |ui| {
                            if self.selected_mode == TrainingMode::ExternalText {
                                if ui.button(localization::tr("open-text")).clicked() {
                                    self.choose_external_text();
                                    ui.close();
                                }
                                if self.external_file_changed {
                                    if ui
                                        .button(localization::tr("file.restart_changed"))
                                        .clicked()
                                        && let Some(path) = self
                                            .users
                                            .active_profile()
                                            .and_then(|p| p.external_text.as_ref())
                                            .map(|p| p.path.clone())
                                    {
                                        self.load_external_text(path);
                                        ui.close();
                                    }
                                } else if let Some(source) = &self.external_source {
                                    let mut position = self.external_start;
                                    let length = source.char_count();
                                    if ui
                                        .add(
                                            egui::Slider::new(&mut position, 0..=length)
                                                .text(localization::tr("position")),
                                        )
                                        .changed()
                                    {
                                        self.set_external_position(position);
                                    }
                                }
                                if !self.external_error.is_empty() {
                                    ui.colored_label(egui::Color32::RED, &self.external_error);
                                }
                            } else {
                                ui.label(localization::tr("generated-on-start"));
                            }
                        });
                    });
                }
                if ui.button(localization::tr("progress")).clicked() {
                    self.progress_open = true;
                }
                ui.menu_button(localization::tr("options"), |ui| {
                    if ui
                        .button(localization::tr("stamina_import.title"))
                        .clicked()
                    {
                        self.legacy_import_view.open = true;
                        ui.close();
                    }
                    if ui.button(localization::tr("audio.title")).clicked() {
                        self.audio_open = true;
                        self.refresh_audio_counts();
                        ui.close();
                    }
                    ui.menu_button(localization::tr("interface-language"), |ui| {
                        let language = self
                            .users
                            .active_profile()
                            .map_or("RU", |p| p.interface_language.as_str())
                            .to_owned();
                        for option in ContentLanguage::ALL {
                            let code = option.code();
                            let name = localization::visual_text(option.name());
                            if ui.selectable_label(language == code, name).clicked() {
                                match self.users.set_interface_language(code) {
                                    Ok(()) => {
                                        localization::set_language(code);
                                        self.catalog.refresh_diagnostics();
                                    }
                                    Err(error) => self.profile_error = error.to_string(),
                                }
                                ui.close();
                            }
                        }
                    });
                    if ui.button(localization::tr("keyboard.manage")).clicked() {
                        self.keyboard_manager.open();
                        ui.close();
                    }
                    if ui.button(localization::tr("background.title")).clicked() {
                        self.background_open = true;
                        let _ = fs::create_dir_all(background::directory());
                        self.background_files = background::images_in(&background::directory());
                        ui.close();
                    }
                    if ui.button(localization::tr("backup-create")).clicked() {
                        if let Some(path) = rfd::FileDialog::new()
                            .add_filter("SQLite", &["sqlite3"])
                            .set_file_name("staminator-backup.sqlite3")
                            .save_file()
                            && let Err(error) = self.export_backup_to(&path)
                        {
                            self.profile_error = localized_error("backup.create_error", error);
                        }
                        ui.close();
                    }
                    if ui.button(localization::tr("backup-check")).clicked() {
                        if let Some(path) = rfd::FileDialog::new()
                            .add_filter("SQLite", &["sqlite3"])
                            .pick_file()
                        {
                            match storage_transfer::prepare_database_restore(path) {
                                Ok(()) => self.profile_error = localization::tr("backup.checked"),
                                Err(error) => {
                                    self.profile_error = localized_error("backup.error", error)
                                }
                            }
                        }
                        ui.close();
                    }
                    if ui
                        .add_enabled(
                            !active,
                            egui::Button::new(localization::tr("backup-restore")),
                        )
                        .clicked()
                    {
                        if let Some(path) = rfd::FileDialog::new()
                            .add_filter("SQLite", &["sqlite3"])
                            .pick_file()
                        {
                            let confirmed =
                                storage_transfer::prepare_database_restore(&path).map(|()| {
                                    let answer = rfd::MessageDialog::new()
                                        .set_title(localization::tr("backup.restore_title"))
                                        .set_description(localization::tr("backup.restore_confirm"))
                                        .set_buttons(rfd::MessageButtons::YesNo)
                                        .show();
                                    answer == rfd::MessageDialogResult::Yes
                                });
                            match confirmed {
                                Ok(true) => match self.restore_backup_from(&path) {
                                    Ok(safety) => {
                                        self.profile_error = localization::format(
                                            "backup.restored",
                                            &FormatArgs::new().insert("path", safety.display()),
                                        );
                                    }
                                    Err(error) => {
                                        self.profile_error =
                                            localized_error("backup.restore_error", error)
                                    }
                                },
                                Ok(false) => {}
                                Err(error) => {
                                    self.profile_error = localized_error("backup.error", error)
                                }
                            }
                        }
                        ui.close();
                    }
                    if ui
                        .checkbox(&mut self.show_keyboard, localization::tr("show-keyboard"))
                        .changed()
                    {
                        self.persist_keyboard_setting();
                    }
                    if ui
                        .checkbox(&mut self.show_hands, localization::tr("show-hands"))
                        .changed()
                    {
                        self.persist_hands_setting();
                    }
                    if ui
                        .button(localization::tr("reset-window-positions"))
                        .clicked()
                    {
                        self.reset_window_placement(ui.ctx());
                        ui.close();
                    }
                    ui.separator();
                    ui.label(localization::format(
                        "content.label",
                        &FormatArgs::new().insert("label", &current_label),
                    ));
                    if self.catalog.diagnostics().is_empty() {
                        ui.small(localization::tr("data.loaded"));
                    } else {
                        ui.small(self.catalog.diagnostics());
                    }
                    if !self.profile_error.is_empty() {
                        ui.colored_label(egui::Color32::RED, &self.profile_error);
                    }
                });
                if ui
                    .add_enabled(!active, egui::Button::new(localization::tr("users")))
                    .clicked()
                {
                    self.profiles_open = true;
                }
                ui.menu_button(localization::tr("help"), |ui| {
                    ui.label(localization::tr("app-description"));
                });
                ui.separator();
                ui.label(format!(
                    "{} / {} · {}",
                    if content_count == 0 {
                        0
                    } else {
                        current_index + 1
                    },
                    content_count,
                    current_label.chars().take(44).collect::<String>()
                ));
            });
        });

        self.refresh_background(root.ctx());
        egui::Panel::bottom("metrics").show(root, |ui| {
            ui.horizontal(|ui| {
                if !self.background_error.is_empty() {
                    ui.colored_label(egui::Color32::RED, &self.background_error);
                    ui.separator();
                }
                ui.label(if active {
                    if snapshot
                        .as_ref()
                        .is_some_and(|s| s.state == SessionState::Paused)
                    {
                        localization::tr("status.paused")
                    } else {
                        localization::tr("status.typing")
                    }
                } else if snapshot.is_some() {
                    localization::tr("status.completed")
                } else {
                    localization::tr("status.waiting")
                });
                ui.separator();
                if let Some(stats) = &stats {
                    ui.label(localization::format(
                        "metric.speed",
                        &FormatArgs::new().insert("value", stats.cpm),
                    ));
                    ui.separator();
                    ui.label(localization::format(
                        "metric.errors",
                        &FormatArgs::new()
                            .count(stats.errors as i64)
                            .insert("percent", format!("{:.1}", stats.error_percent)),
                    ));
                    ui.separator();
                    ui.label(localization::format(
                        "metric.time",
                        &FormatArgs::new()
                            .insert("minutes", stats.elapsed_ms / 60_000)
                            .insert("seconds", format!("{:02}", (stats.elapsed_ms / 1_000) % 60)),
                    ));
                } else {
                    ui.label(localization::tr("metric.empty"));
                }
            });
        });

        let background_settings = self
            .users
            .background_settings()
            .cloned()
            .unwrap_or_default();
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(root, |ui| {
                training_view::draw_training(
                    ui,
                    if snapshot.as_ref().is_some_and(|s| {
                        matches!(s.state, SessionState::Ready | SessionState::Running)
                    }) {
                        &self.session_text
                    } else {
                        ""
                    },
                    position,
                    elapsed,
                    self.users.active_name(),
                    match snapshot.as_ref().map(|s| s.state) {
                        Some(SessionState::Paused) => Some(localization::tr("hint.paused")),
                        Some(SessionState::Stopped) => Some(localization::tr("hint.finished")),
                        None if self.selected_mode == TrainingMode::ExternalText
                            && self.external_text.is_empty() =>
                        {
                            Some(localization::tr("hint.open-text"))
                        }
                        None => Some(localization::tr("hint.start")),
                        _ => None,
                    }
                    .as_deref(),
                    (
                        self.background_texture.as_ref().map(|texture| {
                            (
                                texture,
                                background_mode(background_settings.placement),
                                (u16::from(background_settings.dim_percent.min(100)) * 255 / 100)
                                    as u8,
                            )
                        }),
                        main_scale,
                    ),
                );
            });

        if self.show_keyboard {
            let viewport_id = egui::ViewportId::from_hash_of("keyboard-window");
            let (geometry, scale, areas) = self.window_placement.as_ref().map_or_else(
                || {
                    (
                        default_window_geometry(KEYBOARD_WINDOW, true),
                        root.ctx().pixels_per_point(),
                        Vec::new(),
                    )
                },
                |state| {
                    (
                        state.keyboard_builder,
                        state.keyboard_builder_scale,
                        areas_at_scale(
                            &state.monitor_areas,
                            state.monitor_scale,
                            state.keyboard_builder_scale,
                        ),
                    )
                },
            );
            let rect = safe_window_rect(rect_at_scale(geometry, scale), &areas);
            let mut builder = egui::ViewportBuilder::default()
                .with_title(localization::tr("keyboard"))
                .with_inner_size([rect.width, rect.height])
                .with_min_inner_size([640.0, 250.0])
                .with_maximized(geometry.maximized);
            if root.ctx().input(|i| i.viewport().outer_rect.is_some()) {
                builder = builder.with_position([rect.x, rect.y]);
            }
            let layout = if self.english_layout {
                keyboard::KeyboardLayout::English
            } else {
                keyboard::KeyboardLayout::Russian
            };
            let state = (layout, next_char, keyboard_scale.to_bits());
            if self.last_keyboard_state != Some(state) {
                root.ctx().request_repaint_of(viewport_id);
                self.last_keyboard_state = Some(state);
            }
            let schema = self.keyboard_manager.schema.clone();
            let assignments = self.keyboard_manager.assignments();
            let input_queue = Arc::clone(&self.keyboard_input);
            let unsupported = !matches!(
                self.language(),
                ContentLanguage::Russian | ContentLanguage::English
            ) && self.selected_mode == TrainingMode::Lessons;
            let unsupported_message = localization::tr("keyboard.unsupported_layout");
            root.ctx()
                .show_viewport_deferred(viewport_id, builder, move |ui, _class| {
                    let ctx = ui.ctx();
                    let actions = take_scale_actions(ctx);
                    if !actions.is_empty() {
                        input_queue
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .scale_actions
                            .extend(actions);
                        ctx.request_repaint_of(egui::ViewportId::ROOT);
                    }
                    let events = ctx.input(|input| input.events.clone());
                    let close_requested = ctx.input(|input| input.viewport().close_requested());
                    let snapshot =
                        ctx.input(|input| (input.viewport().clone(), input.content_rect().size()));
                    input_queue
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .viewport = Some(snapshot);
                    queue_keyboard_input(&input_queue, ctx, events, close_requested);
                    if unsupported {
                        egui::CentralPanel::default().show(ui, |ui| {
                            ui.label(&unsupported_message);
                        });
                    } else {
                        scaled_content(ui, keyboard_scale, |ui| {
                            keyboard::draw_keyboard(ui, &schema, layout, &assignments, next_char)
                        });
                    }
                });
        } else {
            self.last_keyboard_state = None;
        }
        if self.show_hands {
            let id = egui::ViewportId::from_hash_of("hands-window");
            let (geometry, scale, areas) = self.window_placement.as_ref().map_or_else(
                || {
                    (
                        default_window_geometry(HANDS_WINDOW, true),
                        root.ctx().pixels_per_point(),
                        Vec::new(),
                    )
                },
                |state| {
                    let scale = state
                        .hands_builder
                        .pixels_per_point
                        .unwrap_or_else(|| root.ctx().pixels_per_point());
                    (
                        state.hands_builder,
                        scale,
                        areas_at_scale(&state.monitor_areas, state.monitor_scale, scale),
                    )
                },
            );
            let rect = safe_window_rect(rect_at_scale(geometry, scale), &areas);
            let mut builder = egui::ViewportBuilder::default()
                .with_title(localization::tr("hands"))
                .with_inner_size([rect.width, rect.height])
                .with_min_inner_size([300.0, 200.0])
                .with_maximized(geometry.maximized);
            if root.ctx().input(|i| i.viewport().outer_rect.is_some()) {
                builder = builder.with_position([rect.x, rect.y]);
            }
            let layout = if self.english_layout {
                keyboard::KeyboardLayout::English
            } else {
                keyboard::KeyboardLayout::Russian
            };
            let unsupported = !matches!(
                self.language(),
                ContentLanguage::Russian | ContentLanguage::English
            ) && self.selected_mode == TrainingMode::Lessons;
            let fingers = keyboard::active_fingers(
                &self.keyboard_manager.schema,
                layout,
                &self.keyboard_manager.assignments(),
                if unsupported { None } else { next_char },
            );
            let queue = Arc::clone(&self.hands_input);
            let state = (layout, next_char, unsupported, hands_scale.to_bits());
            if self.last_hands_state != Some(state) {
                root.ctx().request_repaint_of(id);
                self.last_hands_state = Some(state);
            }
            root.ctx()
                .show_viewport_deferred(id, builder, move |ui, _| {
                    let ctx = ui.ctx();
                    let actions = take_scale_actions(ctx);
                    if !actions.is_empty() {
                        queue
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .scale_actions
                            .extend(actions);
                        ctx.request_repaint_of(egui::ViewportId::ROOT);
                    }
                    let (events, close, snapshot) = ctx.input(|i| {
                        (
                            i.events.clone(),
                            i.viewport().close_requested(),
                            (i.viewport().clone(), i.content_rect().size()),
                        )
                    });
                    queue
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .viewport = Some(snapshot);
                    queue_keyboard_input(&queue, ctx, events, close);
                    scaled_content(ui, hands_scale, |ui| hands::draw_hands(ui, &fingers));
                });
        } else {
            self.last_hands_state = None;
        }
        if self.keyboard_manager.show(root.ctx(), &mut self.users) {
            self.last_keyboard_state = None;
            self.last_hands_state = None;
            root.ctx().request_repaint();
        }
        if self.chooser_open {
            self.show_content_chooser(root.ctx());
        }
        self.show_content_editors(root.ctx());
        self.poll_legacy_media_scan(root.ctx());
        self.poll_legacy_media_commit(root.ctx());
        if self.legacy_import_view.open {
            self.show_stamina_import(root.ctx());
        }
        if self.background_open {
            self.show_background_window(root.ctx());
        }
        if self.audio_open {
            self.show_audio_window(root.ctx());
        }
        if self.profiles_open
            || self.profile_management_open
            || self.profile_delete_confirmation.is_some()
        {
            self.show_profiles(root.ctx());
        }
        if self.progress_open {
            progress_view::show(
                root.ctx(),
                self.users.active_name(),
                self.users.active_records(),
                &mut self.progress_open,
            );
        }
        if self.result_open
            && let Some(stats) = self.last_result.clone()
        {
            let has_next = self.result_completed
                && self.content_mode()
                && self.current_index() + 1 < self.items().len();
            let can_continue = self.session.as_ref().is_some_and(|s| {
                s.stop_reason() == Some(StopReason::Manual) && s.remaining_chars() > 0
            });
            match result_view::show(
                root.ctx(),
                &self.result_title,
                &stats,
                self.result_completed,
                has_next,
                can_continue,
            ) {
                ResultAction::Stay => {}
                ResultAction::Continue => {
                    if self
                        .session
                        .as_mut()
                        .is_some_and(Session::continue_after_stop)
                    {
                        self.result_open = false;
                        self.last_result = None;
                    }
                }
                ResultAction::Retry => {
                    if self.accept_result() {
                        self.start();
                    }
                }
                ResultAction::Next => {
                    if self.accept_result() && self.advance_content() {
                        self.start();
                    }
                }
                ResultAction::Close => {
                    if self.accept_result()
                        && self.result_completed
                        && self.selected_mode == TrainingMode::Lessons
                    {
                        self.advance_content();
                    }
                }
            }
        }
        if active {
            root.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
        }
    }
}

impl eframe::App for StaminatorApp {
    fn ui(&mut self, root: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.sync_music();
        root.ctx()
            .request_repaint_after(std::time::Duration::from_secs(1));
        self.update_window_placement(root.ctx());
        if root.ctx().input(|input| input.viewport().close_requested()) && !self.goodbye_finished {
            root.ctx()
                .send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if self.goodbye_pending.is_none() && self.flush_window_placement() {
                if !self.result_recorded {
                    self.save_external_progress();
                }
                self.ensure_sound_effects();
                if let Some(effects) = &mut self.sound_effects {
                    self.goodbye_pending = Some(effects.play_bye());
                } else {
                    self.goodbye_finished = true;
                    root.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        if let Some(receiver) = &self.goodbye_pending {
            if !matches!(
                receiver.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ) {
                self.goodbye_pending = None;
                self.goodbye_finished = true;
                root.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                root.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(50));
            }
        }
        self.draw(root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placement_frame(app: &mut StaminatorApp, ctx: &egui::Context, info: egui::ViewportInfo) {
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 500.0),
            )),
            ..Default::default()
        };
        raw.viewports.insert(egui::ViewportId::ROOT, info);
        let mut output = ctx.run_ui(raw, |ui| app.update_window_placement(ui.ctx()));
        output.textures_delta.clear();
    }

    #[test]
    fn hands_window_close_preserves_session_and_latest_geometry() {
        let path = test_path();
        let mut app = test_app(path.clone());
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        placement_frame(&mut app, &ctx, egui::ViewportInfo::default());
        app.show_hands = true;
        app.persist_hands_setting();
        app.start();
        let before = app.session.as_ref().unwrap().snapshot(app.now_ms()).state;
        app.hands_input.lock().unwrap().viewport = Some((
            egui::ViewportInfo {
                outer_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(333.0, 120.0),
                    egui::vec2(700.0, 400.0),
                )),
                ..Default::default()
            },
            egui::vec2(700.0, 400.0),
        ));
        queue_keyboard_input(&app.hands_input, &ctx, vec![], true);
        draw_accessible(&mut app, &ctx, vec![]);
        assert!(!app.show_hands);
        assert_eq!(
            app.session.as_ref().unwrap().snapshot(app.now_ms()).state,
            before
        );
        let saved = app.users.window_geometry(HANDS_WINDOW).unwrap().unwrap();
        assert!(!saved.visible);
        assert_eq!(saved.rect.x, 333.0);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn hands_visibility_and_geometry_follow_profiles() {
        let path = test_path();
        let mut app = test_app(path.clone());
        let ctx = egui::Context::default();
        let info = egui::ViewportInfo::default();
        for _ in 0..5 {
            placement_frame(&mut app, &ctx, info.clone());
        }
        app.show_hands = true;
        app.persist_hands_setting();
        {
            let state = app.window_placement.as_mut().unwrap();
            state.hands_restore_pending = false;
            state.settling_frames = 0;
        }
        app.hands_input.lock().unwrap().viewport = Some((
            egui::ViewportInfo {
                outer_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(250.0, 150.0),
                    egui::vec2(700.0, 400.0),
                )),
                inner_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(250.0, 150.0),
                    egui::vec2(700.0, 400.0),
                )),
                ..Default::default()
            },
            egui::vec2(700.0, 400.0),
        ));
        placement_frame(&mut app, &ctx, info.clone());
        assert!(app.flush_window_placement());
        let first = app.users.active_profile_id().to_owned();
        assert_eq!(
            app.users
                .window_geometry(HANDS_WINDOW)
                .unwrap()
                .unwrap()
                .rect
                .x,
            250.0
        );
        app.users.create("Second").unwrap();
        placement_frame(&mut app, &ctx, info.clone());
        assert!(!app.show_hands);
        app.users.select(&first).unwrap();
        placement_frame(&mut app, &ctx, info);
        assert!(app.show_hands);
        assert_eq!(app.window_placement.as_ref().unwrap().hands.rect.x, 250.0);
        app.show_hands = false;
        app.persist_hands_setting();
        let reopened = UserStore::load_from(&path).unwrap();
        assert!(
            !reopened
                .window_geometry(HANDS_WINDOW)
                .unwrap()
                .unwrap()
                .visible
        );
        let _ = fs::remove_file(path);
    }

    #[test]
    fn window_placement_follows_profiles_close_and_reset_across_restart() {
        let path = test_path();
        let mut app = test_app(path.clone());
        let ctx = egui::Context::default();
        let info = egui::ViewportInfo {
            outer_rect: Some(egui::Rect::from_min_size(
                egui::pos2(200.0, 100.0),
                egui::vec2(1020.0, 540.0),
            )),
            inner_rect: Some(egui::Rect::from_min_size(
                egui::pos2(210.0, 130.0),
                egui::vec2(1000.0, 500.0),
            )),
            minimized: Some(false),
            maximized: Some(false),
            ..Default::default()
        };
        for _ in 0..5 {
            placement_frame(&mut app, &ctx, info.clone());
        }
        let keyboard_info = egui::ViewportInfo {
            outer_rect: Some(egui::Rect::from_min_size(
                egui::pos2(350.0, 600.0),
                egui::vec2(920.0, 340.0),
            )),
            inner_rect: Some(egui::Rect::from_min_size(
                egui::pos2(360.0, 630.0),
                egui::vec2(900.0, 300.0),
            )),
            minimized: Some(false),
            maximized: Some(false),
            ..Default::default()
        };
        app.keyboard_input.lock().unwrap().viewport =
            Some((keyboard_info, egui::vec2(900.0, 300.0)));
        placement_frame(&mut app, &ctx, info.clone());
        let first = app.users.active_profile_id().to_owned();
        queue_keyboard_input(&app.keyboard_input, &ctx, vec![], true);
        app.take_keyboard_input();
        assert!(app.flush_window_placement());
        let keyboard = app.users.window_geometry(KEYBOARD_WINDOW).unwrap().unwrap();
        assert_eq!((keyboard.rect.x, keyboard.rect.width), (350.0, 900.0));
        assert_eq!(
            app.users
                .window_geometry(MAIN_WINDOW)
                .unwrap()
                .unwrap()
                .rect
                .x,
            200.0
        );
        assert!(
            !app.users
                .window_geometry(KEYBOARD_WINDOW)
                .unwrap()
                .unwrap()
                .visible
        );

        let second = app.users.create("Second").unwrap().id.clone();
        placement_frame(&mut app, &ctx, info.clone());
        assert!(app.show_keyboard);
        assert_eq!(app.window_placement.as_ref().unwrap().profile_id, second);
        app.users.select(&first).unwrap();
        placement_frame(&mut app, &ctx, info);
        assert!(!app.show_keyboard);
        assert_eq!(app.window_placement.as_ref().unwrap().main.rect.x, 200.0);

        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            app.reset_window_placement(ui.ctx())
        });
        output.textures_delta.clear();
        assert!(app.show_keyboard);
        assert!(app.users.window_geometry(MAIN_WINDOW).unwrap().is_none());
        let reopened = UserStore::load_from(&path).unwrap();
        assert!(
            reopened
                .window_geometry(KEYBOARD_WINDOW)
                .unwrap()
                .unwrap()
                .visible
        );
        let _ = fs::remove_file(path);
    }

    #[test]
    fn minimized_and_maximized_windows_keep_their_normal_rectangle() {
        let mut saved = default_window_geometry(MAIN_WINDOW, true);
        let original = saved.rect;
        let info = egui::ViewportInfo {
            outer_rect: Some(egui::Rect::from_min_size(
                egui::pos2(-32000.0, -32000.0),
                egui::vec2(200.0, 100.0),
            )),
            minimized: Some(true),
            maximized: Some(false),
            ..Default::default()
        };
        sample_window(&mut saved, &info, egui::vec2(200.0, 100.0), 1.0);
        assert_eq!(saved.rect, original);
        let info = egui::ViewportInfo {
            minimized: Some(false),
            maximized: Some(true),
            ..info
        };
        sample_window(&mut saved, &info, egui::vec2(1900.0, 1000.0), 1.0);
        assert!(saved.maximized);
        assert_eq!(saved.rect, original);
    }

    #[test]
    fn saved_position_tracks_physical_screen_coordinates_across_scale_changes() {
        let mut saved = default_window_geometry(MAIN_WINDOW, true);
        saved.rect.x = -900.0;
        saved.rect.y = 250.0;
        saved.pixels_per_point = Some(2.0);
        let restored = rect_at_scale(saved, 1.0);
        assert_eq!((restored.x, restored.y), (-1800.0, 500.0));
        assert_eq!((restored.width, restored.height), (1400.0, 560.0));
    }

    #[test]
    fn keyboard_restore_uses_its_own_scale() {
        let mut app = test_app(test_path());
        let ctx = egui::Context::default();
        ctx.set_embed_viewports(false);
        let mut keyboard = default_window_geometry(KEYBOARD_WINDOW, true);
        keyboard.rect.x = 800.0;
        keyboard.pixels_per_point = Some(1.0);
        let id = egui::ViewportId::from_hash_of("keyboard-window");
        app.window_placement = Some(WindowPlacementState {
            profile_id: app.users.active_profile_id().to_owned(),
            main: default_window_geometry(MAIN_WINDOW, true),
            keyboard,
            hands: default_window_geometry(HANDS_WINDOW, false),
            hands_builder: default_window_geometry(HANDS_WINDOW, false),
            hands_restore_pending: false,
            keyboard_builder: keyboard,
            keyboard_builder_scale: 1.0,
            keyboard_restore_pending: true,
            monitor_areas: Vec::new(),
            monitor_scale: 1.0,
            last_monitor_check: Instant::now(),
            dirty: false,
            changed_at: Instant::now(),
            settling_frames: 0,
        });
        let mut raw = egui::RawInput::default();
        raw.viewports.insert(
            egui::ViewportId::ROOT,
            egui::ViewportInfo {
                outer_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 500.0),
                )),
                native_pixels_per_point: Some(1.0),
                ..Default::default()
            },
        );
        raw.viewports.insert(
            id,
            egui::ViewportInfo {
                native_pixels_per_point: Some(2.0),
                ..Default::default()
            },
        );
        let mut output = ctx.run_ui(raw, |ui| {
            app.update_window_placement(ui.ctx());
            ui.ctx()
                .show_viewport_deferred(id, egui::ViewportBuilder::default(), |_, _| {});
        });
        let correct = output.viewport_output.get(&id).is_some_and(|viewport| {
            viewport.commands.iter().any(
            |command| matches!(command, egui::ViewportCommand::OuterPosition(pos) if pos.x == 400.0)
        )
        });
        output.textures_delta.clear();
        assert!(correct);
    }

    #[test]
    fn missing_position_keeps_saved_position_but_updates_size() {
        let mut saved = default_window_geometry(MAIN_WINDOW, true);
        let position = (saved.rect.x, saved.rect.y);
        sample_window(
            &mut saved,
            &egui::ViewportInfo::default(),
            egui::vec2(1000.0, 500.0),
            1.0,
        );
        assert_eq!((saved.rect.x, saved.rect.y), position);
        assert_eq!((saved.rect.width, saved.rect.height), (1000.0, 500.0));
    }

    #[test]
    fn unavailable_native_position_does_not_send_move_commands() {
        let path = test_path();
        let mut app = test_app(path.clone());
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            app.restore_window_placement(ui.ctx(), true);
        });
        let commands = &output.viewport_output[&egui::ViewportId::ROOT].commands;
        let moved = commands
            .iter()
            .any(|command| matches!(command, egui::ViewportCommand::OuterPosition(_)));
        let resized = commands
            .iter()
            .any(|command| matches!(command, egui::ViewportCommand::InnerSize(_)));
        output.textures_delta.clear();
        assert!(!moved);
        assert!(resized);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn reset_command_in_options_restores_window_defaults() {
        let path = test_path();
        let mut app = test_app(path.clone());
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        placement_frame(&mut app, &ctx, egui::ViewportInfo::default());
        app.show_keyboard = false;
        app.persist_keyboard_setting();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let options = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Опции"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(options)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let reset = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Сбросить расположение окон"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(reset)]);
        assert!(app.show_keyboard);
        assert!(app.users.window_geometry(MAIN_WINDOW).unwrap().is_none());
        assert!(
            app.users
                .window_geometry(KEYBOARD_WINDOW)
                .unwrap()
                .unwrap()
                .visible
        );
        let _ = fs::remove_file(path);
    }

    #[test]
    fn failed_window_save_keeps_pending_changes() {
        let blocker = test_path();
        fs::write(&blocker, b"not a directory").unwrap();
        let mut app = test_app(blocker.join("profiles.json"));
        app.window_placement = Some(WindowPlacementState {
            profile_id: app.users.active_profile_id().to_owned(),
            main: default_window_geometry(MAIN_WINDOW, true),
            keyboard: default_window_geometry(KEYBOARD_WINDOW, true),
            hands: default_window_geometry(HANDS_WINDOW, false),
            hands_builder: default_window_geometry(HANDS_WINDOW, false),
            hands_restore_pending: false,
            keyboard_builder: default_window_geometry(KEYBOARD_WINDOW, true),
            keyboard_builder_scale: 1.0,
            keyboard_restore_pending: false,
            monitor_areas: Vec::new(),
            monitor_scale: 1.0,
            last_monitor_check: Instant::now(),
            dirty: true,
            changed_at: Instant::now(),
            settling_frames: 0,
        });
        assert!(!app.flush_window_placement());
        assert!(app.window_placement.as_ref().unwrap().dirty);
        assert!(!app.profile_error.is_empty());
        fs::remove_file(blocker).unwrap();
    }

    fn test_path() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "staminator-app-{}-{}.json",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn sqlite_catalog_preserves_groups_and_updates_builtin_lessons() {
        let root = test_path().with_extension("directory");
        let builtin = root.join("builtin");
        let user = root.join("user");
        fs::create_dir_all(builtin.join("basics")).unwrap();
        fs::create_dir_all(user.join("practice")).unwrap();
        let builtin_path = builtin.join("basics/first.json");
        let user_path = user.join("practice/custom.json");
        let builtin_lesson = stamina_data::JsonLesson {
            version: 1,
            id: "first".into(),
            title: "First".into(),
            language: "en".into(),
            description: None,
            text: "abc".into(),
        };
        let user_lesson = stamina_data::JsonLesson {
            id: "custom".into(),
            title: "Custom".into(),
            ..builtin_lesson.clone()
        };
        fs::write(&builtin_path, serde_json::to_vec(&builtin_lesson).unwrap()).unwrap();
        fs::write(&user_path, serde_json::to_vec(&user_lesson).unwrap()).unwrap();
        let mut database =
            stamina_data::storage::Database::open(root.join("data.sqlite3")).unwrap();
        let mut catalog = ContentCatalog::fixture_empty();
        catalog.set_lesson_roots(vec![builtin.clone(), user.clone()]);
        sync_catalog_with_database(&mut catalog, &mut database).unwrap();
        assert!(
            catalog
                .lessons(ContentLanguage::English)
                .iter()
                .any(|lesson| lesson.name == "practice / Custom")
        );
        let mut updated = builtin_lesson;
        updated.text = "new".into();
        fs::write(&builtin_path, serde_json::to_vec(&updated).unwrap()).unwrap();
        catalog.set_lesson_roots(vec![builtin, user]);
        sync_catalog_with_database(&mut catalog, &mut database).unwrap();
        assert_eq!(database.lesson("first").unwrap().unwrap().0.text, "new");
        assert_eq!(database.lesson("custom").unwrap().unwrap().0, user_lesson);
        assert_eq!(
            catalog.lesson_groups().get("custom").map(String::as_str),
            Some("practice")
        );
        drop(database);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_builtin_directory_preserves_stored_lessons() {
        let root = test_path().with_extension("missing-builtin");
        let user = root.join("user");
        fs::create_dir_all(&user).unwrap();
        let lesson = stamina_data::JsonLesson {
            version: 1,
            id: "old".into(),
            title: "Old".into(),
            language: "en".into(),
            description: None,
            text: "abc".into(),
        };
        let mut database = stamina_data::storage::Database::open(root.join("db.sqlite3")).unwrap();
        database.save_lesson(&lesson, true).unwrap();
        let custom = stamina_data::JsonLesson {
            id: "custom".into(),
            ..lesson
        };
        fs::write(
            user.join("custom.json"),
            serde_json::to_vec(&custom).unwrap(),
        )
        .unwrap();
        let mut catalog = ContentCatalog::fixture_empty();
        catalog.set_lesson_roots(vec![root.join("missing"), user]);
        sync_catalog_with_database(&mut catalog, &mut database).unwrap();
        assert!(database.lesson("old").unwrap().is_some());
        assert!(database.lesson("custom").unwrap().is_some());
        drop(database);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn app_exports_lesson_and_backup_and_opens_lesson_for_import() {
        let root = test_path().with_extension("transfer");
        fs::create_dir_all(&root).unwrap();
        let mut app = test_app(root.join("fixture.json"));
        let unavailable = root.join("unavailable.sqlite3");
        assert!(app.export_backup_to(&unavailable).is_err());
        assert!(!unavailable.exists());
        app.users =
            UserStore::load_database(root.join("app.sqlite3"), &root.join("legacy.json")).unwrap();
        let lesson = stamina_data::JsonLesson {
            version: 1,
            id: "exported".into(),
            title: "Exported".into(),
            language: "ru".into(),
            description: None,
            text: "текст".into(),
        };
        app.catalog
            .set_stored_lessons(vec![(lesson.clone(), false)]);
        let lesson_path = root.join("lesson.json");
        app.export_lesson_to(0, &lesson_path).unwrap();
        assert!(app.export_lesson_to(0, &lesson_path).is_err());
        app.chooser_open = true;
        app.lesson_transfer_error = "Ошибка переноса".into();
        app.import_lesson_from(&lesson_path).unwrap();
        assert_eq!(app.lesson_editor.as_ref().unwrap().lesson, lesson);
        assert!(!app.chooser_open);
        assert!(app.lesson_transfer_error.is_empty());
        let missing = root.join("missing.json");
        assert!(app.import_lesson_from(&missing).is_err());
        assert_eq!(app.lesson_editor.as_ref().unwrap().lesson.id, "exported");
        let malformed = root.join("malformed.json");
        fs::write(&malformed, "{bad json}").unwrap();
        assert!(app.import_lesson_from(&malformed).is_err());
        assert_eq!(app.lesson_editor.as_ref().unwrap().lesson.text, "текст");
        assert!(app.export_lesson_to(10, &root.join("absent.json")).is_err());
        assert!(!root.join("absent.json").exists());
        let backup = root.join("backup.sqlite3");
        app.export_backup_to(&backup).unwrap();
        storage_transfer::prepare_database_restore(&backup).unwrap();
        assert!(app.export_backup_to(&backup).is_err());
        drop(app);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn catalog_sync_updates_builtin_group_and_keeps_user_lesson_id_conflicts() {
        let root = test_path().with_extension("sync-conflicts");
        let builtin = root.join("builtin");
        fs::create_dir_all(builtin.join("Basics")).unwrap();
        let builtin_path = builtin.join("Basics/shared.json");
        let document = |title: &str, text: &str| stamina_data::JsonLesson {
            version: 1,
            id: "shared".into(),
            title: title.into(),
            language: "en".into(),
            description: None,
            text: text.into(),
        };
        fs::write(
            &builtin_path,
            serde_json::to_vec(&document("Bundled", "bundle text")).unwrap(),
        )
        .unwrap();

        let mut database =
            stamina_data::storage::Database::open(root.join("data.sqlite3")).unwrap();
        let user_lesson = stamina_data::storage::LessonDocument {
            version: 1,
            id: "shared".into(),
            title: "My copy".into(),
            language: "en".into(),
            description: None,
            text: "user text".into(),
        };
        database.create_user_lesson(&user_lesson).unwrap();

        let mut catalog = ContentCatalog::fixture_empty();
        catalog.set_lesson_roots(vec![builtin.clone()]);
        sync_catalog_with_database(&mut catalog, &mut database).unwrap();
        assert_eq!(
            database.lesson("shared").unwrap().unwrap(),
            (user_lesson.clone(), false)
        );
        assert_eq!(
            database
                .get_app_setting("lesson_group:shared")
                .unwrap()
                .as_deref(),
            Some("Basics")
        );
        assert_eq!(
            catalog.lessons(ContentLanguage::English)[0].name,
            "Basics / My copy"
        );

        fs::create_dir_all(builtin.join("Advanced")).unwrap();
        let new_path = builtin.join("Advanced/shared.json");
        fs::write(
            &new_path,
            serde_json::to_vec(&document("Bundled", "changed bundled text")).unwrap(),
        )
        .unwrap();
        fs::remove_file(&builtin_path).unwrap();
        catalog.set_lesson_roots(vec![builtin]);
        sync_catalog_with_database(&mut catalog, &mut database).unwrap();

        // An ID already owned by a user remains theirs, including its saved group.
        assert_eq!(
            database.lesson("shared").unwrap().unwrap(),
            (user_lesson, false)
        );
        assert_eq!(
            database
                .get_app_setting("lesson_group:shared")
                .unwrap()
                .as_deref(),
            Some("Basics")
        );
        assert_eq!(
            catalog.lessons(ContentLanguage::English)[0].name,
            "Basics / My copy"
        );
        drop(database);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn catalog_sync_moves_builtin_group_and_refreshes_display_name() {
        let root = test_path().with_extension("sync-groups");
        let builtin = root.join("builtin");
        fs::create_dir_all(builtin.join("Basics")).unwrap();
        let old_path = builtin.join("Basics/lesson.json");
        let new_path = builtin.join("Advanced/lesson.json");
        let lesson = stamina_data::JsonLesson {
            version: 1,
            id: "grouped".into(),
            title: "Lesson".into(),
            language: "en".into(),
            description: None,
            text: "text".into(),
        };
        fs::write(&old_path, serde_json::to_vec(&lesson).unwrap()).unwrap();

        let mut database =
            stamina_data::storage::Database::open(root.join("data.sqlite3")).unwrap();
        let mut catalog = ContentCatalog::fixture_empty();
        catalog.set_lesson_roots(vec![builtin.clone()]);
        sync_catalog_with_database(&mut catalog, &mut database).unwrap();
        assert_eq!(
            catalog.lessons(ContentLanguage::English)[0].name,
            "Basics / Lesson"
        );

        fs::create_dir_all(new_path.parent().unwrap()).unwrap();
        fs::write(&new_path, serde_json::to_vec(&lesson).unwrap()).unwrap();
        fs::remove_file(&old_path).unwrap();
        catalog.set_lesson_roots(vec![builtin]);
        sync_catalog_with_database(&mut catalog, &mut database).unwrap();

        assert_eq!(
            database
                .get_app_setting("lesson_group:grouped")
                .unwrap()
                .as_deref(),
            Some("Advanced")
        );
        assert_eq!(
            catalog.lessons(ContentLanguage::English)[0].name,
            "Advanced / Lesson"
        );
        drop(database);
        fs::remove_dir_all(root).unwrap();
    }

    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn input(app: &mut StaminatorApp, ctx: &egui::Context, events: Vec<egui::Event>) {
        let released = events
            .iter()
            .filter_map(|event| match event {
                egui::Event::Key { key, .. } => Some(egui::Event::Key {
                    key: *key,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }),
                _ => None,
            })
            .collect();
        let raw = egui::RawInput {
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| app.handle_input(ui.ctx()));
        output.textures_delta.clear();
        let mut output = ctx.run_ui(
            egui::RawInput {
                events: released,
                ..Default::default()
            },
            |_| {},
        );
        output.textures_delta.clear();
    }

    fn draw_accessible(
        app: &mut StaminatorApp,
        ctx: &egui::Context,
        events: Vec<egui::Event>,
    ) -> Vec<(accesskit::NodeId, accesskit::Node)> {
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 800.0),
                )),
                events,
                ..Default::default()
            },
            |ui| app.draw(ui),
        );
        output.textures_delta.clear();
        output
            .platform_output
            .accesskit_update
            .take()
            .unwrap()
            .nodes
    }

    fn accessible_click(id: accesskit::NodeId) -> egui::Event {
        egui::Event::AccessKitActionRequest(accesskit::ActionRequest {
            action: accesskit::Action::Click,
            target_tree: accesskit::TreeId::ROOT,
            target_node: id,
            data: None,
        })
    }

    fn test_app(path: PathBuf) -> StaminatorApp {
        let mut app = StaminatorApp::from_parts(
            ContentCatalog::fixture(),
            true,
            None,
            UserStore::new_at(path),
            String::new(),
            |_| {},
        );
        app.selected_mode = TrainingMode::ExternalText;
        app.english_layout = true;
        app.external_path = Some(PathBuf::from("example.txt"));
        app.external_text = "ab".into();
        app
    }

    #[test]
    fn closed_import_wizard_cancels_next_files_but_polls_partial_commit_and_refreshes() {
        let root = test_path().with_extension("closed-media-commit");
        fs::create_dir_all(&root).unwrap();
        let mut app = database_test_app(root.join("profile.sqlite3"));
        let audio = app.audio_resource_paths();
        audio.ensure_directories().unwrap();
        fs::write(audio.music().join("copied.mp3"), b"already copied").unwrap();
        let backgrounds = app.legacy_media_background_directory();
        fs::create_dir_all(&backgrounds).unwrap();
        fs::write(backgrounds.join("copied.png"), b"already copied").unwrap();
        app.legacy_import_view.open = false;
        app.legacy_import_view.result = "lesson/profile batch saved".into();
        app.legacy_import_view.loading = true;
        app.legacy_import_view.committing = true;

        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (sender, receiver) = std::sync::mpsc::channel();
        app.media_commit = Some((std::sync::Arc::clone(&cancelled), receiver));
        sender
            .send(legacy_media::BatchImportReport {
                entries: vec![
                    legacy_media::BatchImportEntry {
                        source: PathBuf::from("Music/copied.mp3"),
                        kind: legacy_media::MediaKind::Music,
                        outcome: Ok(legacy_media::ImportOutcome::Imported(
                            audio.music().join("copied.mp3"),
                        )),
                    },
                    legacy_media::BatchImportEntry {
                        source: PathBuf::from("Skins/copied.png"),
                        kind: legacy_media::MediaKind::Background,
                        outcome: Ok(legacy_media::ImportOutcome::Imported(
                            backgrounds.join("copied.png"),
                        )),
                    },
                ],
                cancelled: true,
            })
            .unwrap();

        app.poll_legacy_media_commit(&egui::Context::default());

        assert!(cancelled.load(std::sync::atomic::Ordering::Relaxed));
        assert!(app.media_commit.is_none());
        assert!(!app.legacy_import_view.loading);
        assert_eq!(app.audio_counts, Some((0, 1)));
        assert_eq!(app.background_files, vec![backgrounds.join("copied.png")]);
        assert!(
            app.legacy_import_view
                .result
                .contains("lesson/profile batch saved")
        );
        assert!(
            app.legacy_import_view
                .result
                .contains(&localization::tr("stamina_media.cancelled_partial"))
        );
        drop(app);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stale_media_scan_is_cancelled_after_path_changes() {
        let root = test_path().with_extension("stale-media-scan");
        let mut app = database_test_app(root.clone());
        app.legacy_import_view.open = true;
        app.legacy_import_view.directory = Some(root.join("new-source"));
        app.legacy_import_view.loading = true;
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (_sender, receiver) = std::sync::mpsc::channel();
        app.media_scan = Some((
            4,
            root.join("old-source"),
            None,
            std::sync::Arc::clone(&cancelled),
            receiver,
        ));

        app.poll_legacy_media_scan(&egui::Context::default());

        assert!(cancelled.load(std::sync::atomic::Ordering::Relaxed));
        assert!(app.media_scan.is_none());
        assert!(!app.legacy_import_view.loading);
        drop(app);
        let _ = fs::remove_file(root);
    }

    #[test]
    fn closing_preview_cancels_scan_and_disconnected_worker_clears_loading() {
        let root = test_path().with_extension("closed-media-scan");
        let mut app = database_test_app(root.clone());
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (sender, receiver) = std::sync::mpsc::channel();
        app.legacy_import_view.loading = true;
        app.media_scan = Some((0, root.clone(), None, Arc::clone(&cancelled), receiver));
        app.poll_legacy_media_scan(&egui::Context::default());
        assert!(cancelled.load(std::sync::atomic::Ordering::Relaxed));
        assert!(app.media_scan.is_none());
        assert!(!app.legacy_import_view.loading);
        drop(sender);

        let (sender, receiver) = std::sync::mpsc::channel();
        app.legacy_import_view.open = true;
        app.legacy_import_view.directory = Some(root.clone());
        app.legacy_import_view.loading = true;
        app.media_scan = Some((
            app.media_scan_generation,
            root.clone(),
            None,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            receiver,
        ));
        app.poll_legacy_media_scan(&egui::Context::default());
        assert!(app.legacy_import_view.loading);
        drop(sender);
        app.poll_legacy_media_scan(&egui::Context::default());
        assert!(app.media_scan.is_none());
        assert!(!app.legacy_import_view.loading);
        drop(app);
        let _ = fs::remove_file(root);
    }

    #[test]
    fn disconnected_media_commit_reports_worker_failure() {
        let root = test_path();
        let mut app = database_test_app(root.clone());
        let (sender, receiver) = std::sync::mpsc::channel::<legacy_media::BatchImportReport>();
        drop(sender);
        app.media_commit = Some((
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            receiver,
        ));
        app.legacy_import_view.loading = true;
        app.legacy_import_view.committing = true;

        app.poll_legacy_media_commit(&egui::Context::default());

        assert!(app.media_commit.is_none());
        assert!(!app.legacy_import_view.loading);
        assert!(
            app.legacy_import_view
                .result
                .contains(&localization::tr("stamina_media.worker_failed"))
        );
        drop(app);
        let _ = fs::remove_file(root);
    }

    #[test]
    fn stamina_import_can_preview_media_without_encoding_and_keeps_session() {
        let profile_path = test_path();
        let root = test_path();
        fs::create_dir_all(root.join("Data")).unwrap();
        fs::write(
            root.join("Layouts.ini"),
            b"[LAYOUTS]\r\n00000409=en,en,English,abc\r\n",
        )
        .unwrap();
        let source = b"[#] First\r\nabc\r\n";
        fs::write(root.join("Data/lessons.en"), source).unwrap();
        let mut app = test_app(profile_path);
        app.show_keyboard = false;
        app.start();
        let before = app.session_text.clone();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let options = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Опции"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(options)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let menu_item = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Импорт из Stamina"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(menu_item)]);
        assert!(app.legacy_import_view.open);
        app.legacy_import_view.directory = Some(root.clone());
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let button = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Просмотреть данные"))
            .unwrap();
        assert!(!button.1.is_disabled());
        let inspect = button.0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(inspect)]);
        assert!(app.legacy_import_view.inspected);
        assert!(app.legacy_import_view.files.is_empty());
        let encoding = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("UTF-8"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(encoding)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let button = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Просмотреть данные"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(button)]);
        assert!(app.legacy_import_view.inspected);
        assert_eq!(app.legacy_import_view.files.len(), 1);
        assert!(app.legacy_import_view.files[0].selected);
        assert_eq!(app.session_text, before);
        assert_eq!(fs::read(root.join("Data/lessons.en")).unwrap(), source);
        app.legacy_import_view.open = false;
        assert!(app.session.is_some());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stamina_import_window_saves_selected_lessons_to_database() {
        let container = test_path();
        let root = container.join("source");
        fs::create_dir_all(root.join("Data")).unwrap();
        fs::write(
            root.join("Layouts.ini"),
            b"[LAYOUTS]\r\n00000409=en,en,English,abc\r\n",
        )
        .unwrap();
        let source = b"[#] First\r\nabc\r\n";
        fs::write(root.join("Data/lessons.en"), source).unwrap();
        let database_path = container.join("destination.sqlite3");
        let users =
            UserStore::load_database(database_path.clone(), &root.join("missing.json")).unwrap();
        let mut app = StaminatorApp::from_parts(
            ContentCatalog::fixture(),
            false,
            None,
            users,
            String::new(),
            |_| {},
        );
        app.legacy_import_view.open = true;
        app.legacy_import_view.directory = Some(root.clone());
        app.legacy_import_view.encoding = Some(legacy_import_view::Encoding::Utf8);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let inspect = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Просмотреть данные"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(inspect)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let file = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("lessons.en — уроки"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(file)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        assert!(
            nodes
                .iter()
                .find(|(_, node)| node.label() == Some("Импортировать выбранное"))
                .unwrap()
                .1
                .is_disabled()
        );
        let file = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("lessons.en — уроки"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(file)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let import = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Импортировать выбранное"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(import)]);
        assert!(
            app.legacy_import_view.error.is_empty(),
            "{}",
            app.legacy_import_view.error
        );
        assert!(!app.legacy_import_view.result.is_empty());
        let lessons = stamina_data::storage::Database::open(&database_path)
            .unwrap()
            .list_lessons()
            .unwrap();
        assert!(
            lessons
                .iter()
                .any(|(lesson, builtin)| lesson.title == "First"
                    && lesson.text == "abc"
                    && !builtin)
        );
        assert_eq!(fs::read(root.join("Data/lessons.en")).unwrap(), source);
        drop(app);
        fs::remove_dir_all(container).unwrap();
    }

    fn import_click(app: &mut StaminatorApp, ctx: &egui::Context, label: &str) {
        let nodes = draw_accessible(app, ctx, vec![]);
        let id = nodes
            .iter()
            .find(|(_, node)| node.label() == Some(label))
            .unwrap()
            .0;
        draw_accessible(app, ctx, vec![accessible_click(id)]);
        if label == localization::tr("stamina_import.inspect")
            || label == localization::tr("stamina_import.import")
        {
            for _ in 0..2000 {
                if !app.legacy_import_view.loading && app.media_commit.is_none() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
                draw_accessible(app, ctx, vec![]);
            }
            assert!(
                !app.legacy_import_view.loading,
                "media operation did not finish"
            );
            assert!(app.media_commit.is_none(), "media commit did not finish");
        }
    }

    fn import_test_wave() -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&68u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&8000u32.to_le_bytes());
        bytes.extend_from_slice(&16000u32.to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&32u32.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 32]);
        bytes
    }

    #[test]
    fn stamina_import_media_only_preserves_session_and_imports_each_assignment() {
        let container = test_path();
        let root = container.join("source");
        for dir in ["Music", "Menu", "Sound", "Skins"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let wave = import_test_wave();
        for file in [
            "Music/song.wav",
            "Menu/Menu1.wav",
            "Sound/Ow1.wav",
            "Sound/Start1.wav",
            "Sound/Good1.wav",
        ] {
            fs::write(root.join(file), &wave).unwrap();
        }
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 2)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        fs::write(root.join("Skins/Field.png"), png.get_ref()).unwrap();
        let users = UserStore::load_database(
            container.join("app.sqlite3"),
            &container.join("absent.json"),
        )
        .unwrap();
        let mut app = StaminatorApp::from_parts(
            ContentCatalog::fixture(),
            false,
            None,
            users,
            String::new(),
            |_| {},
        );
        app.selected_mode = TrainingMode::ExternalText;
        app.external_text = "ab".into();
        app.start();
        app.legacy_import_view.open = true;
        app.legacy_import_view.directory = Some(root.clone());
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        import_click(&mut app, &ctx, "Просмотреть данные");
        assert!(app.legacy_import_preview.is_none());
        assert_eq!(app.legacy_import_view.media.len(), 5);
        assert!(
            app.legacy_import_view
                .media
                .iter()
                .all(|entry| entry.item.selected)
        );
        import_click(&mut app, &ctx, "Снять выбор: музыка");
        assert!(
            app.legacy_import_view
                .media
                .iter()
                .filter(|entry| entry.kind == legacy_media::MediaKind::Music)
                .all(|entry| !entry.item.selected)
        );
        import_click(&mut app, &ctx, "Выбрать все: музыка");
        assert!(
            app.legacy_import_view
                .media
                .iter()
                .all(|entry| entry.item.selected)
        );
        import_click(&mut app, &ctx, "Импортировать выбранное");
        assert!(
            app.legacy_import_view.error.is_empty(),
            "{}",
            app.legacy_import_view.error
        );
        assert_eq!(
            app.session.as_ref().unwrap().snapshot(0).state,
            SessionState::Ready
        );
        let audio = app.audio_resource_paths();
        assert_eq!(fs::read(audio.music().join("song.wav")).unwrap(), wave);
        assert!(
            !audio
                .music()
                .with_file_name("Menu")
                .join("Menu1.wav")
                .exists()
        );
        assert!(audio.sounds().join("Ow1.wav").is_file());
        assert!(audio.sounds().join("Start/Start1.wav").is_file());
        assert!(audio.sounds().join("Good/Good1.wav").is_file());
        assert!(
            app.legacy_media_background_directory()
                .join("Field.png")
                .is_file()
        );
        assert_eq!(app.audio_counts, Some((3, 1)));
        assert_eq!(fs::read(root.join("Music/song.wav")).unwrap(), wave);
        import_click(&mut app, &ctx, "Импортировать выбранное");
        assert!(app.legacy_import_view.result.contains("пропущено 5"));
        import_click(&mut app, &ctx, "Создать копию");
        import_click(&mut app, &ctx, "Импортировать выбранное");
        assert!(audio.music().join("song (2).wav").is_file());
        assert!(audio.sounds().join("Start/Start1 (2).wav").is_file());
        assert!(
            app.legacy_media_background_directory()
                .join("Field (2).png")
                .is_file()
        );
        assert!(app.session.is_some());
        drop(app);
        fs::remove_dir_all(container).unwrap();
    }

    #[test]
    fn stamina_media_import_blocks_source_destination_before_saving_session() {
        let container = test_path();
        fs::create_dir_all(&container).unwrap();
        let mut app = test_app(container.join("profile.json"));
        let root = app.users.keyboard_directory();
        fs::create_dir_all(root.join("Music")).unwrap();
        fs::create_dir_all(root.join("Data")).unwrap();
        fs::write(root.join("Music/song.wav"), import_test_wave()).unwrap();
        fs::write(
            root.join("Layouts.ini"),
            b"[LAYOUTS]\r\n00000409=en,en,English,abc\r\n",
        )
        .unwrap();
        fs::write(root.join("Data/lessons.en"), b"[#] Lesson\r\nabc\r\n").unwrap();
        app.selected_mode = TrainingMode::ExternalText;
        app.external_text = "ab".into();
        app.start();
        app.legacy_import_view.open = true;
        app.legacy_import_view.directory = Some(root.clone());
        app.legacy_import_view.encoding = Some(legacy_import_view::Encoding::Utf8);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        import_click(&mut app, &ctx, "Просмотреть данные");
        assert!(!app.legacy_import_view.media.is_empty());
        assert!(!app.legacy_import_view.files.is_empty());
        import_click(&mut app, &ctx, "Импортировать выбранное");
        assert!(!app.legacy_import_view.error.is_empty());
        assert_eq!(
            app.session.as_ref().unwrap().snapshot(0).state,
            SessionState::Ready
        );
        assert!(app.last_result.is_none());
        assert_eq!(
            fs::read(root.join("Music/song.wav")).unwrap(),
            import_test_wave()
        );
        assert_eq!(fs::read_dir(root.join("Music")).unwrap().count(), 1);
        drop(app);
        fs::remove_dir_all(container).unwrap();
    }

    #[test]
    fn stamina_media_remains_available_when_text_data_is_missing() {
        let container = test_path();
        let root = container.join("source");
        fs::create_dir_all(root.join("Music")).unwrap();
        fs::write(root.join("Music/song.wav"), import_test_wave()).unwrap();
        let users = UserStore::load_database(
            container.join("app.sqlite3"),
            &container.join("absent.json"),
        )
        .unwrap();
        let mut app = StaminatorApp::from_parts(
            ContentCatalog::fixture(),
            false,
            None,
            users,
            String::new(),
            |_| {},
        );
        app.legacy_import_view.open = true;
        app.legacy_import_view.directory = Some(root);
        app.legacy_import_view.encoding = Some(legacy_import_view::Encoding::Utf8);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        import_click(&mut app, &ctx, "Просмотреть данные");
        assert!(app.legacy_import_preview.is_none());
        assert!(!app.legacy_import_view.notices.is_empty());
        assert_eq!(app.legacy_import_view.media.len(), 1);
        import_click(&mut app, &ctx, "Импортировать выбранное");
        assert!(
            app.legacy_import_view.error.is_empty(),
            "{}",
            app.legacy_import_view.error
        );
        assert!(
            app.audio_resource_paths()
                .music()
                .join("song.wav")
                .is_file()
        );
        drop(app);
        fs::remove_dir_all(container).unwrap();
    }

    #[test]
    fn closed_media_import_keeps_partial_report_and_refreshes_backgrounds() {
        let container = test_path();
        fs::create_dir_all(&container).unwrap();
        let users = UserStore::load_database(
            container.join("app.sqlite3"),
            &container.join("absent.json"),
        )
        .unwrap();
        let mut app = StaminatorApp::from_parts(
            ContentCatalog::fixture(),
            false,
            None,
            users,
            String::new(),
            |_| {},
        );
        let backgrounds = app.legacy_media_background_directory();
        fs::create_dir_all(&backgrounds).unwrap();
        let copied = backgrounds.join("selected.png");
        fs::write(&copied, b"fixture").unwrap();
        app.legacy_import_view.open = false;
        app.legacy_import_view.loading = true;
        app.legacy_import_view.committing = true;
        app.legacy_import_view.result = "DB report".into();
        let (sender, receiver) = std::sync::mpsc::channel();
        sender
            .send(legacy_media::BatchImportReport {
                cancelled: true,
                entries: vec![legacy_media::BatchImportEntry {
                    source: container.join("source/Skins/selected.png"),
                    kind: legacy_media::MediaKind::Background,
                    outcome: Ok(legacy_media::ImportOutcome::Imported(copied.clone())),
                }],
            })
            .unwrap();
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        app.media_commit = Some((Arc::clone(&cancelled), receiver));
        app.poll_legacy_media_scan(&egui::Context::default());
        assert!(app.legacy_import_view.loading);
        app.poll_legacy_media_commit(&egui::Context::default());
        assert!(cancelled.load(std::sync::atomic::Ordering::Relaxed));
        assert!(app.legacy_import_view.result.contains("DB report"));
        assert!(
            app.legacy_import_view
                .result
                .contains(&localization::tr("stamina_media.cancelled_partial"))
        );
        assert!(app.background_files.contains(&copied));
        assert!(!app.legacy_import_view.loading && !app.legacy_import_view.committing);
        drop(app);
        fs::remove_dir_all(container).unwrap();
    }

    #[test]
    fn media_preview_displays_each_diagnostic_and_scan_failure() {
        let container = test_path();
        fs::create_dir_all(&container).unwrap();
        let users = UserStore::load_database(
            container.join("app.sqlite3"),
            &container.join("absent.json"),
        )
        .unwrap();
        let mut app = StaminatorApp::from_parts(
            ContentCatalog::fixture(),
            false,
            None,
            users,
            String::new(),
            |_| {},
        );
        app.legacy_import_view.open = true;
        app.legacy_import_view.inspected = true;
        app.legacy_import_view.directory = Some(container.clone());
        let ctx = egui::Context::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let reasons = [
            legacy_media::MediaIssueReason::Read,
            legacy_media::MediaIssueReason::Invalid,
            legacy_media::MediaIssueReason::Unsupported,
            legacy_media::MediaIssueReason::SymbolicLink,
            legacy_media::MediaIssueReason::NotDirectory,
        ];
        tx.send(Ok(legacy_media::MediaPreview {
            files: vec![],
            issues: reasons
                .iter()
                .map(|&reason| legacy_media::MediaIssue {
                    path: container.join("resource"),
                    reason,
                })
                .collect(),
        }))
        .unwrap();
        app.media_scan = Some((
            0,
            container.clone(),
            None,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            rx,
        ));
        app.legacy_import_view.loading = true;
        app.poll_legacy_media_scan(&ctx);
        assert_eq!(app.legacy_import_view.notices.len(), reasons.len());
        for key in [
            "stamina_import.read_error",
            "stamina_media.invalid",
            "stamina_media.unsupported",
            "stamina_media.symlink",
            "stamina_media.not_directory",
        ] {
            assert!(
                app.legacy_import_view
                    .notices
                    .iter()
                    .any(|notice| notice.contains(&localization::tr(key))),
                "{key}"
            );
        }
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid fixture",
        )))
        .unwrap();
        app.media_scan = Some((
            0,
            container.clone(),
            None,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            rx,
        ));
        app.legacy_import_view.loading = true;
        app.poll_legacy_media_scan(&ctx);
        assert!(!app.legacy_import_view.loading);
        assert!(
            app.legacy_import_view
                .notices
                .last()
                .unwrap()
                .contains(&localization::tr("stamina_media.invalid"))
        );
        drop(app);
        fs::remove_dir_all(container).unwrap();
    }

    #[test]
    fn stamina_media_reports_changed_source_and_keeps_original_session() {
        let container = test_path();
        let root = container.join("source");
        fs::create_dir_all(root.join("Music")).unwrap();
        fs::write(root.join("Music/song.wav"), import_test_wave()).unwrap();
        let users = UserStore::load_database(
            container.join("app.sqlite3"),
            &container.join("absent.json"),
        )
        .unwrap();
        let mut app = StaminatorApp::from_parts(
            ContentCatalog::fixture(),
            false,
            None,
            users,
            String::new(),
            |_| {},
        );
        app.selected_mode = TrainingMode::ExternalText;
        app.external_text = "ab".into();
        app.start();
        app.legacy_import_view.open = true;
        app.legacy_import_view.directory = Some(root.clone());
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        import_click(&mut app, &ctx, "Просмотреть данные");
        let mut changed = import_test_wave();
        *changed.last_mut().unwrap() = 1;
        fs::write(root.join("Music/song.wav"), &changed).unwrap();
        import_click(&mut app, &ctx, "Импортировать выбранное");
        assert!(
            app.legacy_import_view.result.contains("изменился"),
            "{}",
            app.legacy_import_view.result
        );
        assert!(app.legacy_import_view.result.contains("ошибок 1"));
        assert!(!app.audio_resource_paths().music().join("song.wav").exists());
        assert_eq!(
            app.session.as_ref().unwrap().snapshot(0).state,
            SessionState::Ready
        );
        assert_eq!(fs::read(root.join("Music/song.wav")).unwrap(), changed);
        drop(app);
        fs::remove_dir_all(container).unwrap();
    }

    #[test]
    fn stamina_import_reports_bad_files_and_clears_preview_on_encoding_change() {
        let root = test_path();
        fs::create_dir_all(root.join("Data")).unwrap();
        fs::create_dir_all(root.join("Users/Alice")).unwrap();
        fs::write(
            root.join("Layouts.ini"),
            b"[LAYOUTS]\r\n00000409=en,en,English,abc\r\n",
        )
        .unwrap();
        fs::write(root.join("Data/lessons.en"), [0xff]).unwrap();
        fs::write(root.join("Users/Alice/Options.ini"), b"[broken").unwrap();
        let mut app = test_app(test_path());
        app.legacy_import_view.open = true;
        app.legacy_import_view.directory = Some(root.clone());
        app.legacy_import_view.encoding = Some(legacy_import_view::Encoding::Utf8);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        import_click(&mut app, &ctx, "Просмотреть данные");
        assert!(app.legacy_import_view.inspected);
        assert!(app.legacy_import_view.files.is_empty());
        assert_eq!(app.legacy_import_view.profiles.len(), 1);
        assert!(
            app.legacy_import_view
                .notices
                .iter()
                .any(|notice| notice.contains("неверная кодировка"))
        );
        assert!(
            app.legacy_import_view
                .notices
                .iter()
                .any(|notice| notice.contains("повреждён файл настроек"))
        );
        import_click(&mut app, &ctx, "Windows-1251");
        assert!(!app.legacy_import_view.inspected);
        assert!(app.legacy_import_view.profiles.is_empty());
        assert!(app.legacy_import_view.notices.is_empty());
        assert_eq!(fs::read(root.join("Data/lessons.en")).unwrap(), [0xff]);
        assert_eq!(
            fs::read(root.join("Users/Alice/Options.ini")).unwrap(),
            b"[broken"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stamina_import_preview_counts_sentences_and_reports_missing_caps() {
        let root = test_path();
        fs::create_dir_all(root.join("Data")).unwrap();
        fs::write(root.join("Layouts.ini"), b"[LAYOUTS]\r\n00000409=en,en,English,abc\r\n00000419=ru,ru,Russian,abc\r\n[en]\r\nCaps=ABCDEFGHIJKLMNOPQRSTUVWXYZ\r\n").unwrap();
        fs::write(
            root.join("Data/phrases.en"),
            b"First example sentence. Second example sentence!\r\n",
        )
        .unwrap();
        fs::write(root.join("Data/phrases.ru"), "Пример предложения.\r\n").unwrap();
        let mut app = test_app(test_path());
        app.legacy_import_view.open = true;
        app.legacy_import_view.directory = Some(root.clone());
        app.legacy_import_view.encoding = Some(legacy_import_view::Encoding::Utf8);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        import_click(&mut app, &ctx, "Просмотреть данные");
        let english = app
            .legacy_import_view
            .files
            .iter()
            .find(|file| file.label.starts_with("phrases.en"))
            .unwrap();
        assert!(
            english.details.contains("Записей: 2"),
            "{}",
            english.details
        );
        let russian = app
            .legacy_import_view
            .files
            .iter()
            .find(|file| file.label.starts_with("phrases.ru"))
            .unwrap();
        assert!(
            russian.details.contains("Записей: 0"),
            "{}",
            russian.details
        );
        assert!(
            app.legacy_import_view
                .notices
                .iter()
                .any(|notice| notice.contains("phrases.ru") && notice.contains("Caps"))
        );
        drop(app);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stamina_import_preview_marks_existing_lesson_names() {
        let container = test_path();
        let root = container.join("source");
        fs::create_dir_all(root.join("Data")).unwrap();
        fs::write(
            root.join("Layouts.ini"),
            b"[LAYOUTS]\r\n00000409=en,en,English,abc\r\n",
        )
        .unwrap();
        fs::write(root.join("Data/lessons.en"), b"[#] First\r\nabc\r\n").unwrap();
        let users = UserStore::load_database(
            container.join("app.sqlite3"),
            &container.join("missing.json"),
        )
        .unwrap();
        let mut db = users.database().unwrap().unwrap();
        db.create_user_lesson(&stamina_data::JsonLesson {
            version: 1,
            id: "existing".into(),
            title: "first".into(),
            language: "en".into(),
            description: None,
            text: "other".into(),
        })
        .unwrap();
        drop(db);
        let mut app = StaminatorApp::from_parts(
            ContentCatalog::fixture(),
            false,
            None,
            users,
            String::new(),
            |_| {},
        );
        app.legacy_import_view.open = true;
        app.legacy_import_view.directory = Some(root.clone());
        app.legacy_import_view.encoding = Some(legacy_import_view::Encoding::Utf8);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        import_click(&mut app, &ctx, "Просмотреть данные");
        let item = app
            .legacy_import_view
            .files
            .iter()
            .find(|item| item.label.starts_with("lessons.en"))
            .unwrap();
        assert!(
            item.details.contains("имя уже существует"),
            "{}",
            item.details
        );
        drop(app);
        fs::remove_dir_all(container).unwrap();
    }

    #[test]
    fn stamina_import_preview_reports_legacy_file_problems_and_group_lessons() {
        let root = test_path();
        fs::create_dir_all(root.join("Data")).unwrap();
        fs::create_dir_all(root.join("Users/Alice")).unwrap();
        fs::create_dir_all(root.join("Users/Bob")).unwrap();
        fs::write(root.join("Layouts.ini"), b"[LAYOUTS]\r\n00000409=en,en,English,abc\r\n00000419=ru,ru,Russian,abc\r\n[en]\r\nCaps=ABCDEFGHIJKLMNOPQRSTUVWXYZ\r\n").unwrap();
        fs::write(root.join("Data/lessons.en"), b"invalid lesson file").unwrap();
        fs::write(
            root.join("Data/lessons.ru"),
            b"[#]>Group\r\nA group exercise\r\n[#] Valid\r\nabc\r\n[#] \r\nabc\r\n[#] Empty\r\n[#]>Menu\r\n",
        )
        .unwrap();
        fs::write(
            root.join("Data/phrases.en"),
            b"Short. A valid sentence.\0Trailing text.",
        )
        .unwrap();
        fs::write(root.join("Users/Alice/progress.en"), b"bad row\r\n").unwrap();
        fs::write(root.join("Users/Alice/progress.zz"), b"unused").unwrap();
        fs::write(root.join("Users/Bob/progress.en"), [0x98]).unwrap();
        let mut app = test_app(test_path());
        app.legacy_import_view.open = true;
        app.legacy_import_view.directory = Some(root.clone());
        app.legacy_import_view.encoding = Some(legacy_import_view::Encoding::Windows1251);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        import_click(&mut app, &ctx, "Просмотреть данные");
        let notices = app.legacy_import_view.notices.join("\n");
        for expected in [
            "уроки не распознаны",
            "неверная строка истории",
            "неизвестная раскладка истории",
            "неверная кодировка",
            "NUL",
        ] {
            assert!(notices.contains(expected), "{expected}: {notices}");
        }
        let group = app
            .legacy_import_view
            .files
            .iter()
            .find(|file| file.label.starts_with("lessons.ru"))
            .unwrap();
        assert!(group.details.contains("Записей: 2"), "{}", group.details);
        assert!(
            group.details.contains("отклонено кандидатов: 2"),
            "{}",
            group.details
        );
        let phrases = app
            .legacy_import_view
            .files
            .iter()
            .find(|file| file.label.starts_with("phrases.en"))
            .unwrap();
        assert!(
            phrases.details.contains("отклонено кандидатов"),
            "{}",
            phrases.details
        );
        drop(app);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stamina_import_checks_destination_before_stopping_session() {
        let root = test_path();
        fs::create_dir_all(root.join("Data")).unwrap();
        fs::write(
            root.join("Layouts.ini"),
            b"[LAYOUTS]\r\n00000409=en,en,English,abc\r\n",
        )
        .unwrap();
        fs::write(root.join("Data/lessons.en"), b"[#] First\r\nabc\r\n").unwrap();
        let database = root.join("destination.sqlite3");
        let users = UserStore::load_database(database, &root.join("missing.json")).unwrap();
        let mut app = StaminatorApp::from_parts(
            ContentCatalog::fixture(),
            false,
            None,
            users,
            String::new(),
            |_| {},
        );
        app.selected_mode = TrainingMode::ExternalText;
        app.external_text = "ab".into();
        app.start();
        assert_eq!(
            app.session.as_ref().unwrap().snapshot(0).state,
            SessionState::Ready
        );
        app.legacy_import_view.open = true;
        app.legacy_import_view.directory = Some(root.clone());
        app.legacy_import_view.encoding = Some(legacy_import_view::Encoding::Utf8);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        import_click(&mut app, &ctx, "Просмотреть данные");
        import_click(&mut app, &ctx, "Импортировать выбранное");
        assert!(!app.legacy_import_view.error.is_empty());
        assert_eq!(
            app.session.as_ref().unwrap().snapshot(0).state,
            SessionState::Ready
        );
        assert!(app.last_result.is_none());
        drop(app);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stamina_import_shows_preview_and_changed_source_errors() {
        let container = test_path();
        let root = container.join("source");
        fs::create_dir_all(root.join("Data")).unwrap();
        let users = UserStore::load_database(
            container.join("app.sqlite3"),
            &container.join("missing.json"),
        )
        .unwrap();
        let mut app = StaminatorApp::from_parts(
            ContentCatalog::fixture(),
            false,
            None,
            users,
            String::new(),
            |_| {},
        );
        app.legacy_import_view.open = true;
        app.legacy_import_view.directory = Some(root.clone());
        app.legacy_import_view.encoding = Some(legacy_import_view::Encoding::Utf8);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        import_click(&mut app, &ctx, "Просмотреть данные");
        assert!(!app.legacy_import_view.notices.is_empty());
        assert!(app.legacy_import_view.inspected);
        assert!(app.legacy_import_preview.is_none());
        fs::write(
            root.join("Layouts.ini"),
            b"[LAYOUTS]\r\n00000409=en,en,English,abc\r\n",
        )
        .unwrap();
        fs::write(root.join("Data/lessons.en"), b"[#] First\r\nabc\r\n").unwrap();
        import_click(&mut app, &ctx, "Просмотреть данные");
        assert!(app.legacy_import_view.error.is_empty());
        assert!(app.legacy_import_view.inspected);
        fs::write(root.join("Data/lessons.en"), b"[#] Changed\r\nxyz\r\n").unwrap();
        import_click(&mut app, &ctx, "Импортировать выбранное");
        assert!(
            app.legacy_import_view.error.contains("изменились"),
            "{}",
            app.legacy_import_view.error
        );
        assert!(
            app.users
                .database()
                .unwrap()
                .unwrap()
                .list_lessons()
                .unwrap()
                .is_empty()
        );
        drop(app);
        fs::remove_dir_all(container).unwrap();
    }

    #[test]
    fn stamina_import_preserves_current_result_when_save_conflicts() {
        let container = test_path();
        let root = container.join("source");
        fs::create_dir_all(root.join("Data")).unwrap();
        fs::write(
            root.join("Layouts.ini"),
            b"[LAYOUTS]\r\n00000409=en,en,English,abc\r\n",
        )
        .unwrap();
        fs::write(root.join("Data/lessons.en"), b"[#] First\r\nabc\r\n").unwrap();
        let database_path = container.join("app.sqlite3");
        let users =
            UserStore::load_database(database_path.clone(), &container.join("missing.json"))
                .unwrap();
        let mut app = StaminatorApp::from_parts(
            ContentCatalog::fixture(),
            false,
            None,
            users,
            String::new(),
            |_| {},
        );
        app.selected_mode = TrainingMode::ExternalText;
        app.external_text = "ab".into();
        app.start();
        app.type_input_char('a', 1);
        app.legacy_import_view.open = true;
        app.legacy_import_view.directory = Some(root.clone());
        app.legacy_import_view.encoding = Some(legacy_import_view::Encoding::Utf8);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        import_click(&mut app, &ctx, "Просмотреть данные");
        let mut other = stamina_data::storage::Database::open(&database_path).unwrap();
        let snapshot = other.load_snapshot().unwrap();
        other.save_snapshot(&snapshot).unwrap();
        drop(other);
        import_click(&mut app, &ctx, "Импортировать выбранное");
        assert!(!app.legacy_import_view.error.is_empty());
        assert!(app.result_open);
        assert!(!app.result_recorded);
        assert_eq!(app.session.as_ref().unwrap().stats().correct, 1);
        assert!(
            app.users
                .database()
                .unwrap()
                .unwrap()
                .list_lessons()
                .unwrap()
                .is_empty()
        );
        drop(app);
        fs::remove_dir_all(container).unwrap();
    }

    #[test]
    fn stamina_import_profile_conflicts_allow_skip_then_copy() {
        let container = test_path();
        let root = container.join("source");
        fs::create_dir_all(root.join("Data")).unwrap();
        fs::create_dir_all(root.join("Users/Alice")).unwrap();
        fs::write(
            root.join("Layouts.ini"),
            b"[LAYOUTS]\r\n00000409=en,en,English,abc\r\n",
        )
        .unwrap();
        fs::write(root.join("Users/Alice/Options.ini"), b"[COMMON]\r\n").unwrap();
        fs::write(
            root.join("Users/Alice/progress.en"),
            b"01.02.2024\t123\t1.00\t1:02\r\n",
        )
        .unwrap();
        let path = container.join("store.sqlite3");
        let mut users = UserStore::load_database(path.clone(), &root.join("absent.json")).unwrap();
        users.create("Alice").unwrap();
        let original_count = users.profiles().len();
        let mut app = StaminatorApp::from_parts(
            ContentCatalog::fixture(),
            false,
            None,
            users,
            String::new(),
            |_| {},
        );
        app.legacy_import_view.open = true;
        app.legacy_import_view.directory = Some(root.clone());
        app.legacy_import_view.encoding = Some(legacy_import_view::Encoding::Utf8);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        import_click(&mut app, &ctx, "Просмотреть данные");
        assert!(
            app.legacy_import_view.profiles[0]
                .details
                .contains("имя уже существует")
        );
        import_click(&mut app, &ctx, "Импортировать выбранное");
        assert!(
            app.legacy_import_view.error.is_empty(),
            "{}",
            app.legacy_import_view.error
        );
        assert_eq!(app.users.profiles().len(), original_count);
        import_click(&mut app, &ctx, "Создать копию");
        import_click(&mut app, &ctx, "Импортировать выбранное");
        assert!(
            app.legacy_import_view.error.is_empty(),
            "{}",
            app.legacy_import_view.error
        );
        let copy = app
            .users
            .profiles()
            .iter()
            .find(|profile| profile.name == "Alice (2)")
            .unwrap();
        assert_eq!(copy.results.len(), 1);
        drop(app);
        let reopened = UserStore::load_database(path, &root.join("absent.json")).unwrap();
        assert!(
            reopened
                .profiles()
                .iter()
                .any(|profile| profile.name == "Alice (2)" && profile.results.len() == 1)
        );
        fs::remove_dir_all(container).unwrap();
    }

    #[test]
    fn music_starts_with_active_profile_and_updates_after_profile_switch() {
        let path = test_path();
        let mut app = test_app(path.clone());
        let resources = app.audio_resource_paths();
        resources.ensure_directories().unwrap();
        fs::write(resources.music().join("broken.mp3"), b"not an mp3").unwrap();
        let first = app.users.active_profile_id().to_owned();
        app.users
            .set_audio_settings(user_store::AudioSettings {
                music_enabled: false,
                ..Default::default()
            })
            .unwrap();
        app.music_available = true;
        app.sync_music();
        assert_eq!(app.music_profile_id, first);
        let second = app.users.create("Music enabled").unwrap().id.clone();
        app.sync_music();
        assert_eq!(app.music_profile_id, second);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while app.audio_error.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            app.sync_music();
        }
        assert!(
            app.audio_error.contains("broken.mp3"),
            "{}",
            app.audio_error
        );
        drop(app);
        let _ = fs::remove_dir_all(resources.music().parent().unwrap());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn audio_refresh_reports_unusable_resource_folder() {
        let path = test_path();
        let mut app = test_app(path.clone());
        let resources = app.audio_resource_paths();
        fs::create_dir_all(resources.music().parent().unwrap()).unwrap();
        fs::write(resources.sounds(), b"blocks the Sound directory").unwrap();

        app.refresh_audio_counts();

        assert!(app.audio_counts.is_none());
        assert!(app.audio_error.contains("Sound"), "{}", app.audio_error);
        drop(app);
        let _ = fs::remove_dir_all(resources.music().parent().unwrap());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn sound_player_decode_errors_reach_the_audio_status() {
        let path = test_path();
        let mut app = test_app(path.clone());
        let resources = app.audio_resource_paths();
        resources.ensure_directories().unwrap();
        fs::write(resources.sounds().join("broken.wav"), b"not a wave file").unwrap();

        app.play_event(SoundEvent::Error);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while app.audio_error.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            app.play_event(SoundEvent::Error);
        }

        assert!(
            app.audio_error.contains("broken.wav"),
            "{}",
            app.audio_error
        );
        drop(app);
        let _ = fs::remove_dir_all(resources.sounds().parent().unwrap());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn sound_events_follow_profile_settings_and_refreshed_folder() {
        use std::sync::{Mutex, OnceLock, mpsc};
        static TONE_SENDER: OnceLock<Mutex<Option<mpsc::Sender<SoundEvent>>>> = OnceLock::new();
        fn tone(event: SoundEvent) {
            if let Some(sender) = TONE_SENDER.get().unwrap().lock().unwrap().as_ref() {
                let _ = sender.send(event);
            }
        }
        let (sender, receiver) = mpsc::channel();
        *TONE_SENDER.get_or_init(|| Mutex::new(None)).lock().unwrap() = Some(sender);
        let path = test_path();
        let mut app = test_app(path.clone());
        app.play_sound = tone;
        let resources = app.audio_resource_paths();
        resources.ensure_directories().unwrap();
        app.play_event(SoundEvent::Error);
        assert_eq!(
            receiver
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap(),
            SoundEvent::Error
        );
        fs::write(resources.sounds().join("unsupported.txt"), b"x").unwrap();
        app.refresh_audio_counts();
        app.play_event(SoundEvent::Error);
        let first = app.users.active_profile_id().to_owned();
        app.users.create("Silent").unwrap();
        let settings = user_store::AudioSettings {
            effects_enabled: false,
            ..Default::default()
        };
        app.users.set_audio_settings(settings).unwrap();
        app.play_event(SoundEvent::Error);
        app.users.select(&first).unwrap();
        app.play_event(SoundEvent::Start);
        assert_eq!(
            receiver
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap(),
            SoundEvent::Start
        );
        *TONE_SENDER.get().unwrap().lock().unwrap() = None;
        let _ = fs::remove_dir_all(app.users.keyboard_directory());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn changing_another_profiles_audio_settings_does_not_mute_cached_profile() {
        use std::sync::{Mutex, OnceLock, mpsc};
        static TONE_SENDER: OnceLock<Mutex<Option<mpsc::Sender<SoundEvent>>>> = OnceLock::new();
        fn tone(event: SoundEvent) {
            if let Some(sender) = TONE_SENDER.get().unwrap().lock().unwrap().as_ref() {
                let _ = sender.send(event);
            }
        }
        let (sender, receiver) = mpsc::channel();
        *TONE_SENDER.get_or_init(|| Mutex::new(None)).lock().unwrap() = Some(sender);
        let path = test_path();
        let mut app = test_app(path.clone());
        app.play_sound = tone;
        app.audio_resource_paths().ensure_directories().unwrap();
        let profile_a = app.users.active_profile_id().to_owned();

        app.play_event(SoundEvent::Error);
        assert_eq!(
            receiver
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap(),
            SoundEvent::Error
        );
        assert_eq!(app.sound_profile_id, profile_a);

        app.users.create("Profile B").unwrap();
        let profile_b = app.users.active_profile_id().to_owned();
        let settings_b = user_store::AudioSettings {
            effects_enabled: false,
            effects_volume: 0,
            ..Default::default()
        };
        app.users.set_audio_settings(settings_b).unwrap();
        app.apply_cached_audio_settings(&profile_b, settings_b);

        app.users.select(&profile_a).unwrap();
        app.play_event(SoundEvent::Error);
        assert_eq!(
            receiver
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap(),
            SoundEvent::Error
        );
        *TONE_SENDER.get().unwrap().lock().unwrap() = None;

        let _ = fs::remove_dir_all(app.users.keyboard_directory());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn audio_settings_window_scans_isolated_resources_and_renders_controls() {
        let path = test_path();
        let mut app = test_app(path.clone());
        let resources = AudioResources::new(app.users.keyboard_directory());
        resources.ensure_directories().unwrap();
        fs::write(resources.sounds().join("click.wav"), b"wav").unwrap();
        fs::write(resources.music().join("song.mp3"), b"mp3").unwrap();
        app.refresh_audio_counts();
        assert_eq!(app.audio_counts, Some((1, 1)));
        app.audio_open = true;
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 600.0),
                )),
                ..Default::default()
            },
            |ui| app.show_audio_window(ui.ctx()),
        );
        assert!(!output.shapes.is_empty());
        output.textures_delta.clear();
        let settings = user_store::AudioSettings {
            effects_volume: 37,
            music_volume: 64,
            effects_enabled: false,
            ..Default::default()
        };
        app.users.set_audio_settings(settings).unwrap();
        assert_eq!(
            UserStore::load_from(&path)
                .unwrap()
                .audio_settings()
                .unwrap(),
            settings
        );
        app.start();
        let expected_char = app.session_text.chars().next().unwrap();
        app.handle_input_events(&ctx, vec![egui::Event::Text(expected_char.to_string())]);
        assert_eq!(app.session.as_ref().unwrap().retained_position(), 0);
        let _ = fs::remove_file(path);
        let _ = fs::remove_dir_all(app.users.keyboard_directory());
    }

    #[test]
    fn scaling_shortcut_does_not_enter_session_and_is_profile_scoped() {
        let path = test_path();
        let mut app = test_app(path.clone());
        app.start();
        let ctx = egui::Context::default();
        let event = egui::Event::Key {
            key: egui::Key::Equals,
            physical_key: Some(egui::Key::Equals),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::CTRL,
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                events: vec![event, egui::Event::Text("+".into())],
                ..Default::default()
            },
            |ui| {
                let actions = take_scale_actions(ui.ctx());
                app.apply_scale_actions(MAIN_WINDOW, actions);
                app.handle_input_events(ui.ctx(), ui.ctx().input(|i| i.events.clone()));
            },
        );
        output.textures_delta.clear();
        assert_eq!(app.users.window_scale(MAIN_WINDOW).unwrap(), 1.1);
        assert_eq!(app.users.window_scale(KEYBOARD_WINDOW).unwrap(), 1.0);
        assert_eq!(app.session.as_ref().unwrap().retained_position(), 0);
        assert_eq!(
            app.session.as_ref().unwrap().stats_at(app.now_ms()).errors,
            0
        );
        let first = app.users.active_profile_id().to_owned();
        let second = app.users.create("Second").unwrap().id.clone();
        app.users.select(&second).unwrap();
        assert_eq!(app.users.window_scale(MAIN_WINDOW).unwrap(), 1.0);
        app.apply_scale_actions(KEYBOARD_WINDOW, vec![scaling::ScaleAction::Decrease]);
        app.users.select(&first).unwrap();
        assert_eq!(app.users.window_scale(MAIN_WINDOW).unwrap(), 1.1);
        drop(app);
        let reopened = UserStore::load_from(&path).unwrap();
        assert_eq!(reopened.window_scale(MAIN_WINDOW).unwrap(), 1.1);
        let _ = fs::remove_file(path);
    }

    fn scale_wheel() -> egui::Event {
        egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, 1.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::CTRL,
        }
    }

    #[test]
    fn scale_input_respects_focus_and_preserves_typing_with_wheel() {
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput {
            events: vec![scale_wheel(), egui::Event::Text("a".into())],
            ..Default::default()
        };
        raw.viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .focused = Some(false);
        let mut output = ctx.run_ui(raw, |ui| {
            assert!(take_scale_actions(ui.ctx()).is_empty());
            assert_eq!(ui.ctx().input(|i| i.events.len()), 2);
        });
        output.textures_delta.clear();
        let mut raw = egui::RawInput {
            events: vec![scale_wheel(), egui::Event::Text("a".into())],
            ..Default::default()
        };
        raw.viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .focused = Some(true);
        let mut output = ctx.run_ui(raw, |ui| {
            assert_eq!(
                take_scale_actions(ui.ctx()),
                vec![scaling::ScaleAction::Increase]
            );
            ui.ctx().input(|i| {
                assert_eq!(i.smooth_scroll_delta, egui::Vec2::ZERO);
                assert!(i.events.contains(&egui::Event::Text("a".into())));
            });
        });
        output.textures_delta.clear();
    }

    #[test]
    fn deferred_scale_actions_follow_window_and_active_profile() {
        let path = test_path();
        let mut app = test_app(path.clone());
        let first = app.users.active_profile_id().to_owned();
        let ctx = egui::Context::default();
        app.keyboard_input
            .lock()
            .unwrap()
            .scale_actions
            .push(scaling::ScaleAction::Increase);
        app.hands_input
            .lock()
            .unwrap()
            .scale_actions
            .push(scaling::ScaleAction::Decrease);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| app.draw(ui));
        output.textures_delta.clear();
        assert_eq!(app.window_scales, [1.0, 1.1, 0.9]);
        assert_eq!(app.users.window_scale(KEYBOARD_WINDOW).unwrap(), 1.1);
        assert_eq!(app.users.window_scale(HANDS_WINDOW).unwrap(), 0.9);
        let second = app.users.create("Other").unwrap().id.clone();
        app.users.select(&second).unwrap();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| app.draw(ui));
        output.textures_delta.clear();
        assert_eq!(app.window_scales, [1.0; 3]);
        app.users.select(&first).unwrap();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| app.draw(ui));
        output.textures_delta.clear();
        assert_eq!(app.window_scales, [1.0, 1.1, 0.9]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn real_deferred_viewports_apply_shortcuts_without_typing_errors() {
        let path = test_path();
        let mut app = test_app(path.clone());
        app.show_keyboard = true;
        app.show_hands = true;
        app.start();
        let ctx = egui::Context::default();
        ctx.set_embed_viewports(false);
        let mut root = ctx.run_ui(egui::RawInput::default(), |ui| app.draw(ui));
        for name in ["keyboard-window", "hands-window"] {
            let id = egui::ViewportId::from_hash_of(name);
            let callback = root
                .viewport_output
                .get(&id)
                .unwrap()
                .viewport_ui_cb
                .clone()
                .unwrap();
            let mut input = egui::RawInput {
                viewport_id: id,
                events: vec![scale_wheel()],
                ..Default::default()
            };
            input.viewports.insert(
                id,
                egui::ViewportInfo {
                    focused: Some(true),
                    ..Default::default()
                },
            );
            let mut result = ctx.run_ui(input, |ui| callback(ui));
            result.textures_delta.clear();
        }
        root.textures_delta.clear();
        let mut root = ctx.run_ui(egui::RawInput::default(), |ui| app.draw(ui));
        root.textures_delta.clear();
        assert_eq!(app.users.window_scale(KEYBOARD_WINDOW).unwrap(), 1.1);
        assert_eq!(app.users.window_scale(HANDS_WINDOW).unwrap(), 1.1);
        assert_eq!(
            app.session.as_ref().unwrap().stats_at(app.now_ms()).errors,
            0
        );
        assert_eq!(app.session.as_ref().unwrap().retained_position(), 0);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn unsupported_lesson_layout_still_accepts_keyboard_window_scaling() {
        let path = test_path();
        let mut app = test_app(path.clone());
        app.selected_mode = TrainingMode::Lessons;
        app.content_language = ContentLanguage::French;
        app.show_keyboard = true;
        let ctx = egui::Context::default();
        ctx.set_embed_viewports(false);
        let id = egui::ViewportId::from_hash_of("keyboard-window");
        let mut root = ctx.run_ui(egui::RawInput::default(), |ui| app.draw(ui));
        let callback = root
            .viewport_output
            .get(&id)
            .unwrap()
            .viewport_ui_cb
            .clone()
            .unwrap();
        let mut input = egui::RawInput {
            viewport_id: id,
            events: vec![scale_wheel()],
            ..Default::default()
        };
        input.viewports.insert(
            id,
            egui::ViewportInfo {
                focused: Some(true),
                ..Default::default()
            },
        );
        let mut result = ctx.run_ui(input, |ui| callback(ui));
        assert!(!result.shapes.is_empty());
        result.textures_delta.clear();
        root.textures_delta.clear();
        let mut root = ctx.run_ui(egui::RawInput::default(), |ui| app.draw(ui));
        root.textures_delta.clear();
        assert_eq!(app.users.window_scale(KEYBOARD_WINDOW).unwrap(), 1.1);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn closing_scaled_auxiliary_windows_keeps_their_scales() {
        let path = test_path();
        let mut app = test_app(path.clone());
        app.show_keyboard = true;
        app.show_hands = true;
        app.users.set_window_scale(KEYBOARD_WINDOW, 1.5).unwrap();
        app.users.set_window_scale(HANDS_WINDOW, 0.7).unwrap();
        app.keyboard_input.lock().unwrap().close_requested = true;
        app.hands_input.lock().unwrap().close_requested = true;
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| app.draw(ui));
        output.textures_delta.clear();
        assert!(!app.show_keyboard && !app.show_hands);
        assert_eq!(app.users.window_scale(KEYBOARD_WINDOW).unwrap(), 1.5);
        assert_eq!(app.users.window_scale(HANDS_WINDOW).unwrap(), 0.7);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn scale_key_discards_its_text_and_ime_commit() {
        let ctx = egui::Context::default();
        let key = egui::Event::Key {
            key: egui::Key::Plus,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::CTRL,
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                events: vec![
                    key,
                    egui::Event::Text("+".into()),
                    egui::Event::Ime(egui::ImeEvent::Commit("+".into())),
                ],
                ..Default::default()
            },
            |ui| {
                assert_eq!(
                    take_scale_actions(ui.ctx()),
                    vec![scaling::ScaleAction::Increase]
                );
                assert!(ui.ctx().input(|i| i.events.is_empty()));
            },
        );
        output.textures_delta.clear();
    }

    #[test]
    fn background_follows_profile_and_missing_file_falls_back() {
        let path = test_path();
        let image_path = path.with_extension("png");
        image::RgbaImage::from_pixel(2, 2, image::Rgba([20, 40, 60, 255]))
            .save(&image_path)
            .unwrap();
        let mut app = test_app(path.clone());
        let original = app.users.active_profile_id().to_owned();
        let settings = user_store::BackgroundImageSettings {
            image_path: Some(image_path.clone()),
            use_builtin: false,
            placement: user_store::BackgroundPlacement::Fill,
            dim_percent: 50,
        };
        app.users.set_background_settings(settings.clone()).unwrap();
        let ctx = egui::Context::default();
        app.refresh_background(&ctx);
        assert!(app.background_texture.is_some());
        let other = app.users.create("Other").unwrap().id.clone();
        app.users.select(&other).unwrap();
        app.refresh_background(&ctx);
        assert!(app.background_texture.is_some());
        app.users.select(&original).unwrap();
        app.refresh_background(&ctx);
        assert!(app.background_texture.is_some());
        drop(app);
        let mut app = test_app(path.clone());
        app.users = UserStore::load_from(&path).unwrap();
        assert_eq!(app.users.background_settings(), Some(&settings));
        fs::remove_file(&image_path).unwrap();
        app.refresh_background(&ctx);
        assert!(app.background_texture.is_none());
        assert!(!app.background_error.is_empty());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn background_dialog_renders_options_with_the_builtin_art_selected() {
        let path = test_path().with_extension("background-dialog.json");
        let mut app = test_app(path);
        app.background_open = true;
        let ctx = egui::Context::default();
        app.refresh_background(&ctx);

        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 800.0),
                )),
                ..Default::default()
            },
            |ui| app.show_background_window(ui.ctx()),
        );
        assert!(app.background_texture.is_some());
        assert!(!output.shapes.is_empty());
        output.textures_delta.clear();
    }

    fn database_test_app(path: PathBuf) -> StaminatorApp {
        let legacy = path.with_extension("legacy.json");
        let users = UserStore::load_database(path, &legacy).unwrap();
        StaminatorApp::from_parts(
            ContentCatalog::fixture_empty(),
            true,
            None,
            users,
            String::new(),
            |_| {},
        )
    }

    #[test]
    fn phrase_editor_saves_and_reopens_training_content() {
        let root = std::env::temp_dir().join(format!(
            "staminator-phrase-ui-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let mut app = test_app(root.join("profiles.json"));
        app.catalog.set_phrase_root(root.join("phrases"));
        app.selected_mode = TrainingMode::Phrases;
        app.chooser_open = true;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let id = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Добавить фразы"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(id)]);
        app.phrase_editor.as_mut().unwrap().text = "Новая фраза!".into();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let id = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Сохранить фразы"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(id)]);
        assert!(app.phrase_editor.is_none());
        let index = app.catalog.phrases(ContentLanguage::Russian).len() - 1;
        app.select_content(index);
        app.start();
        assert_eq!(app.session_text, "Новая фраза! ");
        for (index, ch) in "Новая фраза! ".chars().enumerate() {
            app.type_input_char(ch, index as u64);
        }
        let mut reopened = ContentCatalog::fixture();
        reopened.set_phrase_root(root.join("phrases"));
        assert!(
            reopened
                .phrases(ContentLanguage::Russian)
                .iter()
                .any(|p| p.text == "Новая фраза! ")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn phrase_editor_rejects_empty_input_and_can_retry() {
        let root = std::env::temp_dir().join(format!(
            "staminator-phrase-retry-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let mut app = test_app(root.join("profile"));
        app.catalog.set_phrase_root(root.join("phrases"));
        app.content_language = ContentLanguage::English;
        app.selected_mode = TrainingMode::Phrases;
        app.phrase_editor = Some(content_editor::PhraseEditor::default());
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let id = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Сохранить фразы"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(id)]);
        assert!(
            app.phrase_editor
                .as_ref()
                .unwrap()
                .error
                .contains("Не удалось")
        );
        app.phrase_editor.as_mut().unwrap().text = "Hello!".into();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let id = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Сохранить фразы"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(id)]);
        assert!(app.phrase_editor.is_none());
        assert!(
            app.catalog
                .phrases(ContentLanguage::English)
                .iter()
                .any(|p| p.text == "Hello! ")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn builtin_lesson_is_not_opened_for_overwriting() {
        let root = std::env::temp_dir().join(format!(
            "staminator-builtin-edit-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let builtin = root.join("builtin");
        fs::create_dir_all(&builtin).unwrap();
        let path = builtin.join("one.json");
        let original =
            r#"{"version":1,"id":"builtin","title":"Built in","language":"ru","text":"original"}"#;
        fs::write(&path, original).unwrap();
        let mut app = test_app(root.join("profile"));
        app.catalog
            .set_lesson_roots(vec![builtin, root.join("user")]);
        app.selected_mode = TrainingMode::Lessons;
        app.chooser_open = true;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let id = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Изменить выбранный урок"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(id)]);
        let editor = app.lesson_editor.as_ref().unwrap();
        assert!(editor.path.is_none());
        assert!(editor.error.contains("Встроенный урок"));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn editor_keeps_invalid_content_on_validation_error() {
        let root = std::env::temp_dir().join(format!(
            "staminator-editor-invalid-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let builtin = root.join("builtin");
        let user = root.join("user");
        fs::create_dir_all(&builtin).unwrap();
        fs::write(
            builtin.join("one.json"),
            r#"{"version":1,"id":"used","title":"Existing","language":"ru","text":"original"}"#,
        )
        .unwrap();
        let mut app = test_app(root.join("profiles.json"));
        app.catalog.set_lesson_roots(vec![builtin.clone(), user]);
        app.lesson_editor = Some(content_editor::LessonEditor::new("xx"));
        let editor = app.lesson_editor.as_mut().unwrap();
        editor.lesson.id = "used".into();
        editor.lesson.title = "Edited".into();
        editor.lesson.text = "new".into();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let id = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Сохранить урок"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(id)]);
        assert!(app.lesson_editor.as_ref().unwrap().error.contains("язык"));
        app.lesson_editor.as_mut().unwrap().lesson.language = "ru".into();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let id = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Сохранить урок"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(id)]);
        let editor = app.lesson_editor.as_ref().unwrap();
        assert!(editor.error.contains("используется"));
        assert_eq!(editor.lesson.text, "new");
        assert!(
            fs::read_to_string(builtin.join("one.json"))
                .unwrap()
                .contains("original")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn english_lesson_validation_error_is_localized_and_preserves_editor_content() {
        let root = test_path().with_extension("english-validation");
        let mut app = database_test_app(root.join("profiles.sqlite3"));
        app.users.set_interface_language("EN").unwrap();
        app.sync_profile_language();
        let mut editor = content_editor::LessonEditor::new("en");
        editor.lesson.version = 2;
        editor.lesson.id = "valid-id".into();
        editor.lesson.title = "Valid title".into();
        editor.lesson.text = "Keep this text".into();
        app.lesson_editor = Some(editor);

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let save = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Save lesson"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(save)]);

        let editor = app.lesson_editor.as_ref().unwrap();
        assert_eq!(
            editor.error,
            "Could not save lesson: unsupported lesson version 2"
        );
        assert_eq!(editor.lesson.text, "Keep this text");
        drop(app);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn editor_reports_invalid_lesson_and_phrase_storage_errors() {
        let mut app = test_app(test_path());
        app.lesson_editor = Some(content_editor::LessonEditor::new("ru"));
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let id = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Сохранить урок"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(id)]);
        assert!(
            app.lesson_editor
                .as_ref()
                .unwrap()
                .error
                .contains("каталог")
        );
        app.lesson_editor = None;
        app.phrase_editor = Some(content_editor::PhraseEditor {
            text: "Фраза".into(),
            error: String::new(),
        });
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let id = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Сохранить фразы"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(id)]);
        assert!(
            app.phrase_editor
                .as_ref()
                .unwrap()
                .error
                .contains("Не удалось сохранить")
        );
    }

    #[test]
    fn editor_generates_saves_edits_and_reloads_a_lesson() {
        let root = std::env::temp_dir().join(format!(
            "staminator-editor-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let builtin = root.join("builtin");
        let user = root.join("user");
        fs::create_dir_all(&builtin).unwrap();
        let mut app = test_app(root.join("profiles.json"));
        app.catalog
            .set_lesson_roots(vec![builtin.clone(), user.clone()]);
        app.selected_mode = TrainingMode::Lessons;
        app.chooser_open = true;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let id = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Создать урок"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(id)]);
        let editor = app.lesson_editor.as_mut().unwrap();
        editor.lesson.id = "my-lesson".into();
        editor.lesson.title = "Мой урок".into();
        editor.symbols = "аб".into();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let id = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Добавить упражнение"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(id)]);
        assert!(
            app.lesson_editor
                .as_ref()
                .unwrap()
                .lesson
                .text
                .starts_with("аааббб")
        );
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let id = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Сохранить урок"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(id)]);
        assert!(app.lesson_editor.is_none());
        app.start();
        let generated = app.session_text.clone();
        for (index, ch) in generated.chars().enumerate() {
            app.type_input_char(ch, index as u64);
        }
        assert_eq!(app.session.as_ref().unwrap().remaining_chars(), 0);
        let catalog = stamina_data::load_lesson_catalog(&[builtin, user.clone()]);
        assert_eq!(catalog.lessons[0].lesson.id, "my-lesson");
        app.session = None;
        app.chooser_open = true;
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let id = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Изменить выбранный урок"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(id)]);
        app.lesson_editor.as_mut().unwrap().lesson.text = "новый текст".into();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let id = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Сохранить урок"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(id)]);
        assert_eq!(app.exercise(), "новый текст");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sqlite_lesson_editor_create_edit_and_reopen_round_trip() {
        let root = std::env::temp_dir().join(format!(
            "staminator-sqlite-editor-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir_all(&root).unwrap();
        let database_path = root.join("staminator.sqlite3");
        let legacy_path = root.join("legacy.json");
        let mut app = test_app(root.join("test-profile.json"));
        app.users = UserStore::load_database(database_path.clone(), &legacy_path).unwrap();
        app.catalog.set_stored_lessons(vec![]);
        app.selected_mode = TrainingMode::Lessons;
        app.chooser_open = true;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();

        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let create = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Создать урок"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(create)]);
        let editor = app.lesson_editor.as_mut().unwrap();
        editor.lesson.id = "sqlite-round-trip".into();
        editor.lesson.title = "SQLite round trip".into();
        editor.lesson.text = "first text".into();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let save = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Сохранить урок"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(save)]);
        assert!(app.lesson_editor.is_none());

        let restarted_users =
            UserStore::load_database(database_path.clone(), &legacy_path).unwrap();
        let database = restarted_users.database().unwrap().unwrap();
        let lessons = database.list_lessons().unwrap();
        assert_eq!(lessons.len(), 1);
        assert_eq!(lessons[0].0.text, "first text");
        assert!(!lessons[0].1);
        drop(database);
        let mut restarted = test_app(root.join("second-profile.json"));
        restarted.users = restarted_users;
        restarted.catalog.set_stored_lessons(lessons);
        restarted.selected_mode = TrainingMode::Lessons;
        restarted.chooser_open = true;
        draw_accessible(&mut restarted, &ctx, vec![]);
        let nodes = draw_accessible(&mut restarted, &ctx, vec![]);
        let edit = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Изменить выбранный урок"))
            .unwrap()
            .0;
        draw_accessible(&mut restarted, &ctx, vec![accessible_click(edit)]);
        assert_eq!(
            restarted.lesson_editor.as_ref().unwrap().lesson.id,
            "sqlite-round-trip"
        );
        restarted.lesson_editor.as_mut().unwrap().lesson.text = "edited text".into();
        let nodes = draw_accessible(&mut restarted, &ctx, vec![]);
        let save = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Сохранить урок"))
            .unwrap()
            .0;
        draw_accessible(&mut restarted, &ctx, vec![accessible_click(save)]);
        assert!(restarted.lesson_editor.is_none());

        let reopened = stamina_data::storage::Database::open(&database_path).unwrap();
        let saved = reopened.lesson("sqlite-round-trip").unwrap().unwrap();
        assert_eq!(saved.0.text, "edited text");
        assert!(!saved.1);
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sqlite_lesson_editor_rejects_builtin_duplicate_and_invalid_documents() {
        let root = std::env::temp_dir().join(format!(
            "staminator-sqlite-editor-errors-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir_all(&root).unwrap();
        let database_path = root.join("staminator.sqlite3");
        let legacy_path = root.join("legacy.json");
        let users = UserStore::load_database(database_path.clone(), &legacy_path).unwrap();
        let mut database = users.database().unwrap().unwrap();
        let built_in = stamina_data::storage::LessonDocument {
            version: 1,
            id: "protected".into(),
            title: "Built in".into(),
            language: "ru".into(),
            description: None,
            text: "original".into(),
        };
        let user_lesson = stamina_data::storage::LessonDocument {
            version: 1,
            id: "already-used".into(),
            title: "Existing user lesson".into(),
            language: "ru".into(),
            description: None,
            text: "existing".into(),
        };
        database.save_lesson(&built_in, true).unwrap();
        database.save_lesson(&user_lesson, false).unwrap();
        let stored = database.list_lessons().unwrap();
        drop(database);

        let mut app = test_app(root.join("unused-profile.json"));
        app.users = users;
        app.catalog.set_stored_lessons(stored);
        app.selected_mode = TrainingMode::Lessons;
        app.selected_lessons[0] = Some("protected".into());
        app.chooser_open = true;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let edit = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Изменить выбранный урок"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(edit)]);
        assert_eq!(app.lesson_editor.as_ref().unwrap().lesson.text, "original");
        app.lesson_editor.as_mut().unwrap().lesson.text = "user edit".into();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let save = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Сохранить урок"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(save)]);
        let mut db = app.users.database().unwrap().unwrap();
        db.sync_builtin_lessons(&[built_in]).unwrap();
        assert_eq!(db.lesson("protected").unwrap().unwrap().0.text, "user edit");
        drop(db);
        let reopened = stamina_data::storage::Database::open(&database_path).unwrap();
        let (saved, built_in) = reopened.lesson("protected").unwrap().unwrap();
        assert_eq!(saved.text, "user edit");
        assert!(!built_in);
        drop(reopened);
        app.lesson_editor = None;

        // A new document cannot take the ID of an existing user document.
        app.chooser_open = true;
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let create = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Создать урок"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(create)]);
        let editor = app.lesson_editor.as_mut().unwrap();
        editor.lesson.id = "already-used".into();
        editor.lesson.title = "Duplicate".into();
        editor.lesson.text = "new".into();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let save = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Сохранить урок"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(save)]);
        assert!(
            app.lesson_editor
                .as_ref()
                .unwrap()
                .error
                .contains("уже существует")
        );

        // Invalid documents are rejected while the editor keeps the entered content.
        let editor = app.lesson_editor.as_mut().unwrap();
        editor.lesson.title.clear();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let save = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Сохранить урок"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(save)]);
        let editor = app.lesson_editor.as_ref().unwrap();
        assert!(editor.error.contains("название"));
        assert_eq!(editor.lesson.id, "already-used");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sqlite_lesson_editor_reports_database_open_failure() {
        let root = std::env::temp_dir().join(format!(
            "staminator-sqlite-editor-db-error-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir_all(&root).unwrap();
        let database_path = root.join("staminator.sqlite3");
        let legacy_path = root.join("legacy.json");
        let mut app = test_app(root.join("unused-profile.json"));
        app.users = UserStore::load_database(database_path.clone(), &legacy_path).unwrap();
        fs::remove_file(&database_path).unwrap();
        fs::create_dir(&database_path).unwrap();
        app.lesson_editor = Some(content_editor::LessonEditor::new("ru"));
        let editor = app.lesson_editor.as_mut().unwrap();
        editor.lesson.id = "lesson".into();
        editor.lesson.title = "Lesson".into();
        editor.lesson.text = "text".into();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let save = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Сохранить урок"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(save)]);
        assert!(
            app.lesson_editor
                .as_ref()
                .unwrap()
                .error
                .contains("Не удалось открыть базу")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sqlite_keyboard_visibility_option_persists_as_global_setting() {
        let root = std::env::temp_dir().join(format!(
            "staminator-sqlite-keyboard-setting-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir_all(&root).unwrap();
        let database_path = root.join("staminator.sqlite3");
        let legacy_path = root.join("legacy.json");
        let mut app = test_app(root.join("unused-profile.json"));
        app.users = UserStore::load_database(database_path.clone(), &legacy_path).unwrap();
        app.show_keyboard = false;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let options = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Опции"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(options)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let checkbox = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Показывать клавиатуру"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(checkbox)]);
        assert!(app.show_keyboard);
        let reopened = UserStore::load_database(database_path, &legacy_path).unwrap();
        let database = reopened.database().unwrap().unwrap();
        assert_eq!(
            database
                .get_app_setting("show_keyboard")
                .unwrap()
                .as_deref(),
            Some("true")
        );
        drop(database);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sqlite_lesson_editor_rejects_changing_existing_id() {
        let root = std::env::temp_dir().join(format!(
            "staminator-sqlite-editor-id-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir_all(&root).unwrap();
        let database_path = root.join("staminator.sqlite3");
        let legacy_path = root.join("legacy.json");
        let users = UserStore::load_database(database_path, &legacy_path).unwrap();
        let mut database = users.database().unwrap().unwrap();
        let lesson = stamina_data::storage::LessonDocument {
            version: 1,
            id: "fixed-id".into(),
            title: "Lesson".into(),
            language: "ru".into(),
            description: None,
            text: "original".into(),
        };
        database.save_lesson(&lesson, false).unwrap();
        let stored = database.list_lessons().unwrap();
        drop(database);
        let mut app = test_app(root.join("unused-profile.json"));
        app.users = users;
        app.catalog.set_stored_lessons(stored);
        app.selected_mode = TrainingMode::Lessons;
        app.selected_lessons[0] = Some("fixed-id".into());
        app.chooser_open = true;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let edit = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Изменить выбранный урок"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(edit)]);
        let editor = app.lesson_editor.as_mut().unwrap();
        editor.lesson.id = "changed-id".into();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let save = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Сохранить урок"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(save)]);
        assert!(
            app.lesson_editor
                .as_ref()
                .unwrap()
                .error
                .contains("Изменение ID")
        );
        assert_eq!(app.lesson_editor.as_ref().unwrap().lesson.id, "changed-id");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sqlite_lesson_editor_reports_missing_record_after_catalog_load() {
        let root = std::env::temp_dir().join(format!(
            "staminator-sqlite-editor-missing-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir_all(&root).unwrap();
        let database_path = root.join("staminator.sqlite3");
        let legacy_path = root.join("legacy.json");
        let users = UserStore::load_database(database_path.clone(), &legacy_path).unwrap();
        let mut database = users.database().unwrap().unwrap();
        let lesson = stamina_data::storage::LessonDocument {
            version: 1,
            id: "removed-after-load".into(),
            title: "Lesson".into(),
            language: "ru".into(),
            description: None,
            text: "original".into(),
        };
        database.save_lesson(&lesson, false).unwrap();
        let catalog_lessons = database.list_lessons().unwrap();
        database.delete_lesson(&lesson.id).unwrap();
        drop(database);

        let mut app = test_app(root.join("unused-profile.json"));
        app.users = users;
        app.catalog.set_stored_lessons(catalog_lessons);
        app.selected_mode = TrainingMode::Lessons;
        app.selected_lessons[0] = Some(lesson.id.clone());
        app.chooser_open = true;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let edit = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Изменить выбранный урок"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(edit)]);
        assert_eq!(app.lesson_editor.as_ref().unwrap().lesson.id, lesson.id);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let save = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Сохранить урок"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(save)]);
        let editor = app.lesson_editor.as_ref().unwrap();
        assert!(editor.error.contains("Урок не найден"));
        assert_eq!(editor.lesson.text, "original");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn refresh_preserves_lesson_id_and_new_lesson_can_be_completed() {
        let root = std::env::temp_dir().join(format!(
            "staminator-refresh-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let nested = root.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let lesson = |id: &str, text: &str| {
            format!(r#"{{"version":1,"id":"{id}","title":"{id}","language":"ru","text":"{text}"}}"#)
        };
        std::fs::write(root.join("one.json"), lesson("b", "ab")).unwrap();
        std::fs::write(root.join("two.json"), lesson("c", "cd")).unwrap();
        let mut app = test_app(root.join("profiles.json"));
        app.catalog.set_lesson_roots(vec![root.clone()]);
        app.selected_mode = TrainingMode::Lessons;
        app.content_language = ContentLanguage::Russian;
        app.select_content(1);
        assert_eq!(app.exercise(), "cd");
        std::fs::write(nested.join("new.json"), lesson("a", "xy")).unwrap();
        std::fs::write(nested.join("bad.json"), "{").unwrap();
        app.catalog.refresh_lessons();
        assert_eq!(app.exercise(), "cd");
        assert!(app.catalog.lesson_diagnostics().contains("bad.json"));
        app.select_content(0);
        app.start();
        app.type_input_char('x', 1);
        app.type_input_char('y', 2);
        assert_eq!(app.session.as_ref().unwrap().remaining_chars(), 0);
        assert!(app.advance_content());
        assert_eq!(app.exercise(), "ab");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stopped_session_is_saved_once_to_active_profile() {
        let path = std::env::temp_dir().join(format!(
            "staminator-controller-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut app = test_app(path.clone());
        app.start();
        app.type_input_char('x', 0);
        app.type_input_char('a', 0);
        app.toggle_pause();
        app.type_input_char('b', 0);
        assert_eq!(app.session.as_ref().unwrap().remaining_chars(), 1);
        app.stop();
        app.stop();
        app.record_current_result(None);
        assert!(app.result_open);
        assert!(!app.result_completed);
        let records = UserStore::load_from(&path).unwrap();
        assert_eq!(records.active_records().len(), 1);
        let result = &records.active_records()[0];
        assert_eq!((result.correct, result.errors), (1, 1));
        assert_eq!(result.exercise, "example.txt");
        assert_eq!(result.layout, "layout.en");
        assert_eq!(result.stop_reason, "manual");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn continue_button_keeps_one_result_until_final_acceptance() {
        let path = test_path();
        let mut app = test_app(path.clone());
        app.show_keyboard = false;
        app.start();
        app.type_input_char('x', 0);
        app.type_input_char('a', 0);
        app.stop();
        assert!(app.users.active_records().is_empty());
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let button = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Продолжить"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(button)]);
        assert!(!app.result_open);
        input(&mut app, &ctx, vec![egui::Event::Text("b".into())]);
        assert!(app.result_completed);
        app.accept_result();
        app.accept_result();
        let records = UserStore::load_from(&path).unwrap();
        assert_eq!(records.active_records().len(), 1);
        assert_eq!(
            (
                records.active_records()[0].correct,
                records.active_records()[0].errors
            ),
            (2, 1)
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn time_limit_stops_free_mode_but_not_lessons() {
        let mut app = test_app(test_path());
        app.start();
        app.type_input_char('a', 0);
        app.check_time_limit(300_000);
        assert_eq!(
            app.session.as_ref().unwrap().stop_reason(),
            Some(StopReason::TimeLimit)
        );
        assert!(app.result_open);
        app.selected_mode = TrainingMode::Lessons;
        app.start();
        let ch = app.session_text.chars().next().unwrap();
        app.type_input_char(ch, 0);
        app.check_time_limit(300_000);
        assert!(!app.result_open);
    }

    #[test]
    fn keyboard_events_start_pause_resume_and_complete() {
        let path = test_path();
        let mut app = test_app(path.clone());
        let ctx = egui::Context::default();
        input(
            &mut app,
            &ctx,
            vec![key(egui::Key::Space), egui::Event::Text(" ".into())],
        );
        assert_eq!(app.session.as_ref().unwrap().snapshot(0).position, 0);
        input(
            &mut app,
            &ctx,
            vec![egui::Event::Text("xa".into()), key(egui::Key::F9)],
        );
        let paused = app.session.as_ref().unwrap().snapshot(app.now_ms());
        assert_eq!(
            (paused.state, paused.correct, paused.errors),
            (SessionState::Paused, 1, 1)
        );
        input(
            &mut app,
            &ctx,
            vec![key(egui::Key::Space), egui::Event::Text(" ".into())],
        );
        assert_eq!(app.session.as_ref().unwrap().snapshot(0).position, 1);
        input(&mut app, &ctx, vec![egui::Event::Text("b".into())]);
        assert!(app.result_open && app.result_completed);
        assert_eq!(app.users.active_records().len(), 0);
        app.accept_result();
        assert_eq!(app.users.active_records().len(), 1);
        input(&mut app, &ctx, vec![egui::Event::Text("a".into())]);
        assert_eq!(app.users.active_records().len(), 1);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn deferred_keyboard_queue_delivers_text_and_hotkeys_to_the_parent() {
        let path = test_path();
        let mut app = test_app(path.clone());
        let ctx = egui::Context::default();

        queue_keyboard_input(
            &app.keyboard_input,
            &ctx,
            vec![key(egui::Key::Space), egui::Event::Text(" ".into())],
            false,
        );
        let events = app.take_keyboard_input();
        app.handle_input_events(&ctx, events);
        assert_eq!(
            app.session.as_ref().unwrap().snapshot(0).state,
            SessionState::Ready
        );
        assert_eq!(app.session.as_ref().unwrap().snapshot(0).position, 0);

        queue_keyboard_input(
            &app.keyboard_input,
            &ctx,
            vec![egui::Event::Text("a".into()), key(egui::Key::F9)],
            false,
        );
        let events = app.take_keyboard_input();
        app.handle_input_events(&ctx, events);
        let snapshot = app.session.as_ref().unwrap().snapshot(app.now_ms());
        assert_eq!(snapshot.state, SessionState::Paused);
        assert_eq!(snapshot.correct, 1);
        assert_eq!(snapshot.position, 1);

        drop(app);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn deferred_keyboard_close_updates_visibility_and_persists_setting() {
        let path = test_path();
        let settings = path.with_extension("settings.txt");
        let mut app = test_app(path.clone());
        app.keyboard_setting_path = Some(settings.clone());
        let ctx = egui::Context::default();

        queue_keyboard_input(&app.keyboard_input, &ctx, vec![], true);
        let events = app.take_keyboard_input();
        app.handle_input_events(&ctx, events);

        assert!(!app.show_keyboard);
        assert_eq!(fs::read_to_string(&settings).unwrap(), "false");
        drop(app);
        fs::remove_file(settings).unwrap();
        let _ = fs::remove_file(path);
    }

    #[test]
    fn escape_stops_and_modal_blocks_input() {
        let path = test_path();
        let mut app = test_app(path.clone());
        let ctx = egui::Context::default();
        input(
            &mut app,
            &ctx,
            vec![key(egui::Key::Space), egui::Event::Text("a".into())],
        );
        app.background_open = true;
        input(&mut app, &ctx, vec![egui::Event::Text("b".into())]);
        assert_eq!(app.session.as_ref().unwrap().snapshot(0).position, 1);
        app.background_open = false;
        app.chooser_open = true;
        input(&mut app, &ctx, vec![key(egui::Key::Escape)]);
        assert_eq!(
            app.session.as_ref().unwrap().snapshot(0).state,
            SessionState::Running
        );
        app.chooser_open = false;
        input(&mut app, &ctx, vec![key(egui::Key::Escape)]);
        assert!(app.result_open);
        assert!(!app.result_completed);
        app.accept_result();
        assert_eq!(app.users.active_records().len(), 1);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn copy_shortcut_stops_session_and_does_not_repeat_result() {
        let path = test_path();
        let mut app = test_app(path.clone());
        let ctx = egui::Context::default();
        input(
            &mut app,
            &ctx,
            vec![key(egui::Key::Space), egui::Event::Text("a".into())],
        );
        input(&mut app, &ctx, vec![egui::Event::Copy]);
        assert!(app.result_open);
        assert!(!app.result_completed);
        app.accept_result();
        assert_eq!(app.users.active_records().len(), 1);
        input(&mut app, &ctx, vec![egui::Event::Copy]);
        assert_eq!(app.users.active_records().len(), 1);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn pause_toggle_and_empty_external_text_are_safe() {
        let mut app = test_app(test_path());
        app.external_text.clear();
        app.start();
        assert!(app.session.is_none());
        app.toggle_pause();
        app.external_text = "ab".into();
        app.start();
        app.toggle_pause();
        assert_eq!(
            app.session.as_ref().unwrap().snapshot(0).state,
            SessionState::Paused
        );
        app.toggle_pause();
        assert_eq!(
            app.session.as_ref().unwrap().snapshot(0).state,
            SessionState::Ready
        );
    }

    #[test]
    fn content_selection_is_independent_for_language_and_mode() {
        let mut app = test_app(test_path());
        app.content_language = ContentLanguage::English;
        app.selected_mode = TrainingMode::Lessons;
        app.select_content(1);
        assert_eq!(app.current_label(), "EN words");
        assert!(!app.advance_content());
        app.content_language = ContentLanguage::Russian;
        assert_eq!(app.current_label(), "RU home row");
        assert!(app.advance_content());
        app.selected_mode = TrainingMode::Phrases;
        assert_eq!(app.current_label(), "Кот спит.");
        app.content_language = ContentLanguage::English;
        assert_eq!(app.current_label(), "Cats nap.");
        app.selected_mode = TrainingMode::Lessons;
        assert_eq!(app.current_label(), "EN words");
    }

    #[test]
    fn changing_interface_language_keeps_lesson_and_keyboard_layout() {
        let path = test_path();
        let mut app = test_app(path.clone());
        app.users.set_content_language("EN").unwrap();
        app.sync_profile_language();
        app.selected_mode = TrainingMode::Lessons;
        app.select_content(1);
        let selected = app.current_label();
        let layout = app.english_layout;
        app.users.set_interface_language("ES").unwrap();
        app.sync_profile_language();
        assert_eq!(app.language(), ContentLanguage::English);
        assert_eq!(app.current_label(), selected);
        assert_eq!(app.english_layout, layout);
        let reopened = UserStore::load_from(&path).unwrap();
        assert_eq!(reopened.active_profile().unwrap().interface_language, "ES");
        assert_eq!(reopened.active_profile().unwrap().content_language, "EN");
        localization::set_language("RU");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn training_selection_restores_with_profile_and_remains_independent_of_translation() {
        let path = test_path();
        let mut app = test_app(path.clone());
        let original = app.users.active_profile_id().to_owned();
        app.selected_mode = TrainingMode::AllKeys;
        app.english_layout = true;
        app.persist_training_selection();
        app.users.set_interface_language("FR").unwrap();
        app.sync_profile_language();
        assert!(app.selected_mode == TrainingMode::AllKeys);
        assert!(app.english_layout);
        app.users.create("Second").unwrap();
        app.sync_profile_language();
        app.sync_profile_training();
        assert!(app.selected_mode == TrainingMode::Lessons);
        assert!(!app.english_layout);
        app.users.select(&original).unwrap();
        app.sync_profile_language();
        app.sync_profile_training();
        assert!(app.selected_mode == TrainingMode::AllKeys);
        assert!(app.english_layout);
        let reopened = UserStore::load_from(&path).unwrap();
        assert_eq!(
            reopened.active_profile().unwrap().selected_mode.as_deref(),
            Some("mode.all-keys")
        );
        assert_eq!(
            reopened
                .active_profile()
                .unwrap()
                .selected_layout
                .as_deref(),
            Some("layout.en")
        );
        localization::set_language("RU");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn restored_phrase_mode_falls_back_to_lessons_when_language_has_no_phrases() {
        let path = test_path();
        let mut app = test_app(path.clone());
        app.users.set_content_language("FA").unwrap();
        app.users
            .set_training_selection("mode.phrases", "layout.en")
            .unwrap();
        app.sync_profile_language();
        app.sync_profile_training();
        assert_eq!(app.content_language, ContentLanguage::Persian);
        assert!(app.selected_mode == TrainingMode::Lessons);
        assert!(app.english_layout);
        assert!(app.catalog.phrases(app.language()).is_empty());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn committed_ime_text_advances_a_lesson() {
        let mut app = test_app(test_path());
        app.external_text = "سلام".into();
        app.start();
        let ctx = egui::Context::default();
        input(
            &mut app,
            &ctx,
            vec![egui::Event::Ime(egui::ImeEvent::Commit("سلام".into()))],
        );
        assert_eq!(
            app.session.as_ref().unwrap().stop_reason(),
            Some(StopReason::Completed)
        );
    }

    #[test]
    fn switching_profile_saves_running_session_to_previous_profile() {
        let path = test_path();
        let mut app = test_app(path.clone());
        let original = app.users.active_profile_id().to_owned();
        app.start();
        app.type_input_char('a', 1);
        assert!(app.save_before_switch());
        assert_eq!(app.users.active_records().len(), 1);
        app.users.create("Second").unwrap();
        assert!(app.users.active_records().is_empty());
        app.users.select(&original).unwrap();
        assert_eq!(app.users.active_records()[0].correct, 1);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn switching_is_blocked_if_session_result_cannot_be_saved() {
        let blocker = test_path();
        fs::write(&blocker, "not a directory").unwrap();
        let mut app = test_app(blocker.join("profiles.json"));
        app.start();
        app.type_input_char('a', 1);
        assert!(!app.save_before_switch());
        assert!(app.result_open);
        assert!(!app.result_recorded);
        assert_eq!(app.session.as_ref().unwrap().stats().correct, 1);
        assert!(!app.profile_error.is_empty());
        let _ = fs::remove_file(blocker);
    }

    #[test]
    fn all_bundled_languages_select_and_complete_their_own_lessons() {
        let path = test_path();
        let mut app = test_app(path.clone());
        let lessons = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../lessons");
        app.catalog.set_lesson_roots(vec![lessons]);
        for language in ContentLanguage::ALL {
            app.users.set_content_language(language.code()).unwrap();
            app.sync_profile_language();
            app.selected_mode = TrainingMode::Lessons;
            assert!(
                !app.catalog.lessons(language).is_empty(),
                "{}",
                language.code()
            );
            app.select_content(0);
            let first = app
                .catalog
                .lesson_id(language, app.current_index())
                .unwrap()
                .to_owned();
            let text = app.current_exercise().unwrap().text.clone();
            app.start();
            for (i, ch) in text.chars().enumerate() {
                app.type_input_char(ch, i as u64 + 1);
            }
            app.open_stopped_result();
            assert!(app.result_completed, "{}", language.code());
            app.accept_result();
            assert!(app.advance_content());
            assert_ne!(
                app.catalog
                    .lesson_id(language, app.current_index())
                    .unwrap(),
                first
            );
        }
        let reopened = UserStore::load_from(&path).unwrap();
        let profile = reopened.active_profile().unwrap();
        for language in ContentLanguage::ALL {
            assert_eq!(
                profile
                    .selected_lessons
                    .get(language.code())
                    .map(String::as_str),
                app.catalog.lesson_id(language, 1)
            );
        }
        let _ = fs::remove_file(path);
    }

    #[test]
    fn missing_content_is_reported_and_does_not_start_a_session() {
        let mut app = test_app(test_path());
        app.catalog = ContentCatalog::fixture_empty();
        for language in [ContentLanguage::Russian, ContentLanguage::English] {
            app.content_language = language;
            for mode in [
                TrainingMode::Lessons,
                TrainingMode::Phrases,
                TrainingMode::Letters,
            ] {
                app.selected_mode = mode;
                assert!(app.current_label().contains("Нет"));
                app.start();
                assert!(app.session.is_none());
            }
        }
        app.show_keyboard = false;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let _ = draw_accessible(&mut app, &ctx, vec![]);
    }

    #[test]
    fn each_mode_starts_in_both_languages_and_all_keys_follow_layout() {
        let mut app = test_app(test_path());
        for language in [ContentLanguage::Russian, ContentLanguage::English] {
            app.content_language = language;
            for mode in [
                TrainingMode::Lessons,
                TrainingMode::Phrases,
                TrainingMode::Letters,
                TrainingMode::AllKeys,
            ] {
                app.selected_mode = mode;
                app.session = None;
                app.start();
                let session = app.session.as_ref().expect("mode has content");
                assert!(session.next_expected().is_some());
                app.stop();
            }
        }
        app.selected_mode = TrainingMode::AllKeys;
        app.content_language = ContentLanguage::Russian;
        app.english_layout = true;
        let english = app.generated_text();
        assert!(english.chars().all(|c| "asdfjkl; ".contains(c)));
        app.content_language = ContentLanguage::English;
        app.english_layout = false;
        let russian = app.generated_text();
        assert!(russian.chars().all(|c| "фывапролдж ".contains(c)));
    }

    #[test]
    fn content_language_persists_per_profile_independently_of_keyboard_layout() {
        let path = test_path();
        let mut app = test_app(path.clone());
        app.selected_mode = TrainingMode::Lessons;
        app.content_language = ContentLanguage::English;
        app.users.set_content_language("EN").unwrap();
        app.users.set_interface_language("EN").unwrap();
        app.sync_profile_language();
        app.english_layout = false;
        assert_eq!(app.current_label(), "EN home row");
        assert_eq!(localization::tr("options"), "Options");
        let english_id = app.users.active_profile_id().to_owned();
        let russian_id = app.users.create("Русский профиль").unwrap().id.clone();
        assert_eq!(app.users.active_profile().unwrap().content_language, "RU");
        app.users.select(&english_id).unwrap();
        app.sync_profile_language();
        assert_eq!(app.content_language, ContentLanguage::English);
        assert_eq!(app.users.active_profile().unwrap().content_language, "EN");
        let loaded = UserStore::load_from(path.clone()).unwrap();
        assert_eq!(loaded.active_profile().unwrap().content_language, "EN");
        app.users.select(&russian_id).unwrap();
        app.sync_profile_language();
        assert_eq!(app.content_language, ContentLanguage::Russian);
        assert_eq!(localization::tr("options"), "Опции");
        assert_eq!(app.users.active_profile().unwrap().content_language, "RU");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn long_external_session_saves_absolute_position_after_trimming() {
        let profile_path = test_path();
        let text_path = test_path();
        fs::write(&text_path, format!("{} конец", "я".repeat(200))).unwrap();
        let mut app = test_app(profile_path.clone());
        app.selected_mode = TrainingMode::ExternalText;
        app.load_external_text(text_path.clone());
        app.start();
        for _ in 0..150 {
            app.type_input_char('я', 100);
        }
        let session = app.session.as_ref().unwrap();
        assert_eq!(session.snapshot(100).position, 150);
        assert_eq!(session.retained_position(), 128);
        app.stop();
        app.accept_result();
        assert_eq!(
            app.users
                .active_profile()
                .unwrap()
                .external_text
                .as_ref()
                .unwrap()
                .position,
            300
        );
        app.restore_external_text();
        assert_eq!(app.external_text, format!("{} конец", "я".repeat(50)));
        fs::remove_file(text_path).unwrap();
        fs::remove_file(profile_path).unwrap();
    }

    #[test]
    fn external_stream_crosses_fragments_without_losing_position_or_history() {
        let profile_path = test_path();
        let text_path = test_path();
        let content = format!("{}\r\n  конец", "я".repeat(1300));
        fs::write(&text_path, &content).unwrap();
        let mut app = test_app(profile_path.clone());
        app.selected_mode = TrainingMode::ExternalText;
        app.load_external_text(text_path.clone());
        assert!(app.external_text.chars().count() <= 512);
        app.start();
        for _ in 0..1100 {
            app.type_input_char('я', 100);
            assert!(app.session_text.chars().count() <= 640);
            assert!(app.external_positions.len() <= 512);
        }
        app.type_input_char('x', 100);
        assert_eq!(app.external_start, 1100);
        app.stop();
        app.accept_result();
        assert_eq!(
            app.users
                .active_profile()
                .unwrap()
                .external_text
                .as_ref()
                .unwrap()
                .position,
            2200
        );
        app.restore_external_text();
        assert_eq!(app.external_text, format!("{} конец", "я".repeat(200)));
        fs::remove_file(text_path).unwrap();
        fs::remove_file(profile_path).unwrap();
    }

    #[test]
    fn external_progress_does_not_advance_when_file_changes_during_session() {
        let profile_path = test_path();
        let text_path = test_path();
        fs::write(&text_path, "я текст").unwrap();
        let mut app = test_app(profile_path.clone());
        app.selected_mode = TrainingMode::ExternalText;
        app.load_external_text(text_path.clone());
        app.start();
        app.type_input_char('я', 100);
        fs::write(&text_path, "другой текст").unwrap();
        app.stop();
        app.accept_result();
        assert!(app.external_error.contains("изменился"));
        assert_eq!(
            app.users
                .active_profile()
                .unwrap()
                .external_text
                .as_ref()
                .unwrap()
                .position,
            0
        );
        fs::remove_file(text_path).unwrap();
        fs::remove_file(profile_path).unwrap();
    }

    #[test]
    fn changed_external_file_can_be_restarted_from_menu() {
        let profile_path = test_path();
        let text_path = test_path();
        fs::write(&text_path, "старый текст").unwrap();
        let mut app = test_app(profile_path.clone());
        app.show_keyboard = false;
        app.selected_mode = TrainingMode::ExternalText;
        app.load_external_text(text_path.clone());
        fs::write(&text_path, "новый текст").unwrap();
        app.restore_external_text();
        assert!(app.external_error.contains("изменился"));
        app.users.set_interface_language("EN").unwrap();
        app.sync_profile_language();

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let menu = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Exercise"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(menu)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let restart = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Restart from the changed file"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(restart)]);
        assert!(app.external_error.is_empty());
        assert_eq!(app.external_text, "новый текст");
        assert_eq!(
            app.users
                .active_profile()
                .unwrap()
                .external_text
                .as_ref()
                .unwrap()
                .position,
            0
        );
        fs::remove_file(text_path).unwrap();
        fs::remove_file(profile_path).unwrap();
    }

    #[test]
    fn selecting_external_position_survives_reload_with_utf8_and_whitespace() {
        let profile_path = test_path();
        let text_path = test_path();
        fs::write(&text_path, "я\r\n  бв").unwrap();
        let mut app = test_app(profile_path.clone());
        app.selected_mode = TrainingMode::ExternalText;
        app.load_external_text(text_path.clone());
        app.set_external_position(2);
        assert_eq!(app.external_text, "бв");
        assert_eq!(
            app.users
                .active_profile()
                .unwrap()
                .external_text
                .as_ref()
                .unwrap()
                .position,
            6
        );
        app.restore_external_text();
        assert_eq!(app.external_text, "бв");
        fs::remove_file(text_path).unwrap();
        fs::remove_file(profile_path).unwrap();
    }

    #[test]
    fn invalid_saved_offset_and_deleted_file_do_not_overwrite_progress() {
        let profile_path = test_path();
        let text_path = test_path();
        fs::write(&text_path, "я текст").unwrap();
        let mut app = test_app(profile_path.clone());
        app.selected_mode = TrainingMode::ExternalText;
        app.load_external_text(text_path.clone());
        let mut saved = app
            .users
            .active_profile()
            .unwrap()
            .external_text
            .clone()
            .unwrap();
        saved.position = 1;
        app.users.set_external_progress(saved).unwrap();
        app.restore_external_text();
        assert!(app.external_error.contains("Позиция"));
        app.load_external_text(text_path.clone());
        app.start();
        app.type_input_char('я', 100);
        fs::remove_file(text_path).unwrap();
        app.stop();
        app.accept_result();
        assert!(app.external_error.contains("проверить файл"));
        assert_eq!(
            app.users
                .active_profile()
                .unwrap()
                .external_text
                .as_ref()
                .unwrap()
                .position,
            0
        );
        fs::remove_file(profile_path).unwrap();
    }

    #[test]
    fn external_file_loading_preserves_previous_text_on_error() {
        let path = test_path();
        let mut app = test_app(test_path());
        app.start();
        fs::write(&path, "Привет\r\n !").unwrap();
        app.load_external_text(path.clone());
        assert_eq!(app.external_text, "Привет !");
        assert!(app.external_error.is_empty());
        assert!(app.session.is_none());
        fs::write(&path, [0xCF, 0xF0, 0xE8]).unwrap();
        app.load_external_text(path.clone());
        assert!(app.external_error.contains("UTF-8"));
        assert_eq!(app.external_text, "Привет !");
        fs::write(&path, " \r\n ").unwrap();
        app.load_external_text(path.clone());
        assert!(!app.external_error.is_empty());
        assert_eq!(app.external_text, "Привет !");
        fs::remove_file(&path).unwrap();
        app.load_external_text(path);
        assert!(app.external_error.contains("Не удалось открыть файл"));
        assert_eq!(app.external_text, "Привет !");
    }

    #[test]
    fn external_progress_roundtrips_per_profile_and_rejects_changed_file() {
        let store_path = test_path();
        let text_path = store_path.with_extension("txt");
        fs::write(&text_path, "я\r\n  бв").unwrap();
        let mut app = test_app(store_path.clone());
        app.load_external_text(text_path.clone());
        app.start();
        app.type_input_char('я', 1);
        app.type_input_char('x', 2);
        app.stop();
        app.accept_result();
        app.accept_result();
        assert_eq!(app.external_text, " бв");

        let mut reopened = test_app(store_path.clone());
        reopened.users = UserStore::load_from(&store_path).unwrap();
        reopened.restore_external_text();
        assert_eq!(reopened.external_text, " бв");
        assert_eq!(
            reopened
                .users
                .active_profile()
                .unwrap()
                .external_text
                .as_ref()
                .unwrap()
                .position,
            2
        );
        reopened.users.create("Другой").unwrap();
        reopened.restore_external_text();
        assert!(reopened.external_text.is_empty());
        let original = reopened.users.profiles()[0].id.clone();
        reopened.users.select(&original).unwrap();
        fs::write(&text_path, "я\r\n  бг").unwrap();
        reopened.restore_external_text();
        assert!(reopened.external_text.is_empty());
        assert!(reopened.external_error.contains("изменился"));
        fs::remove_file(text_path).unwrap();
        reopened.restore_external_text();
        assert!(reopened.external_error.contains("Не удалось открыть"));
    }

    #[test]
    fn keyboard_preference_roundtrips_and_missing_defaults_to_visible() {
        let path = test_path().with_extension("txt");
        assert!(load_keyboard_setting_from(Some(&path)));
        assert!(load_keyboard_setting_from(None));
        save_keyboard_setting_to(Some(&path), false);
        assert!(!load_keyboard_setting_from(Some(&path)));
        save_keyboard_setting_to(Some(&path), true);
        assert!(load_keyboard_setting_from(Some(&path)));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn default_keyboard_setting_path_follows_appdata() {
        let expected = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .map(|base| base.join("Staminator").join("settings.txt"));
        assert_eq!(keyboard_setting_path(), expected);
    }

    #[test]
    fn generated_training_continues_and_phrases_advance() {
        let mut app = test_app(test_path());
        app.selected_mode = TrainingMode::AllKeys;
        app.start();
        let first = app.session_text.clone();
        for ch in first.chars() {
            app.type_input_char(ch, 0);
        }
        assert!(app.session_text.len() > first.len());
        assert_eq!(
            app.session.as_ref().unwrap().snapshot(0).state,
            SessionState::Running
        );
        app.selected_mode = TrainingMode::Letters;
        app.start();
        assert!(!app.session_text.is_empty());
        app.selected_mode = TrainingMode::Phrases;
        app.start();
        let first = app.session_text.clone();
        let first_phrase_index = app.selected_content[app.content_slot()];
        for ch in first.chars() {
            app.type_input_char(ch, 0);
        }
        assert_ne!(app.selected_content[app.content_slot()], first_phrase_index);
        assert!(
            app.selected_content[app.content_slot()] < app.catalog.phrases(app.language()).len()
        );
        assert!(app.session_text.len() > first.len());
    }

    #[test]
    fn main_view_renders_ready_active_paused_and_result_states() {
        let path = test_path();
        let mut app = test_app(path.clone());
        app.show_keyboard = false;
        let ctx = egui::Context::default();
        let render = |app: &mut StaminatorApp| {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| app.draw(ui));
            assert!(!output.shapes.is_empty());
            output.textures_delta.clear();
        };
        render(&mut app);
        app.start();
        render(&mut app);
        app.type_input_char('a', 0);
        app.toggle_pause();
        render(&mut app);
        app.stop();
        render(&mut app);
        assert!(app.result_open);
        app.accept_result();
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn accessible_start_and_stop_buttons_record_the_session() {
        let path = test_path();
        let mut app = test_app(path.clone());
        app.show_keyboard = false;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let start = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("СТАРТ"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(start)]);
        assert!(app.session.is_some());
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let stop = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("СТОП"))
            .unwrap()
            .0;
        app.type_input_char('a', 0);
        draw_accessible(&mut app, &ctx, vec![accessible_click(stop)]);
        assert!(app.result_open);
        app.accept_result();
        assert_eq!(app.users.active_records().len(), 1);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn accessible_menu_opens_lesson_chooser_and_selects_lesson() {
        let mut app = test_app(test_path());
        app.show_keyboard = false;
        app.content_language = ContentLanguage::English;
        app.selected_mode = TrainingMode::Lessons;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let menu = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Занятие"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(menu)]);
        assert!(app.chooser_open);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let lesson = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("2. EN words"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(lesson)]);
        assert_eq!(app.current_label(), "EN home row");
        assert!(app.chooser_open);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        assert_eq!(app.chooser_preview, Some(1));
        let choose = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Выбрать…"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(choose)]);
        assert_eq!(app.current_label(), "EN words");
        assert!(!app.chooser_open);
    }

    #[test]
    fn narrow_lesson_chooser_keeps_selection_and_action_accessible() {
        let mut app = test_app(test_path());
        app.show_keyboard = false;
        app.selected_mode = TrainingMode::Lessons;
        app.content_language = ContentLanguage::English;
        app.chooser_open = true;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let draw = |app: &mut StaminatorApp, events: Vec<egui::Event>| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(460.0, 900.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| app.draw(ui),
            );
            output.textures_delta.clear();
            output.platform_output.accesskit_update.unwrap().nodes
        };
        draw(&mut app, vec![]);
        let nodes = draw(&mut app, vec![]);
        let lesson = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("2. EN words"))
            .unwrap()
            .0;
        draw(&mut app, vec![accessible_click(lesson)]);
        assert_eq!(app.chooser_preview, Some(1));
        let nodes = draw(&mut app, vec![]);
        let choose = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Выбрать…"))
            .unwrap()
            .0;
        draw(&mut app, vec![accessible_click(choose)]);
        assert_eq!(app.current_label(), "EN words");
        assert!(!app.chooser_open);
    }

    #[test]
    fn double_click_selects_and_closes_chooser() {
        let mut app = test_app(test_path());
        app.show_keyboard = false;
        app.selected_mode = TrainingMode::Lessons;
        app.content_language = ContentLanguage::English;
        app.chooser_open = true;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let bounds = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("2. EN words"))
            .unwrap()
            .1
            .bounds()
            .unwrap();
        let pos = egui::pos2(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        for _ in 0..2 {
            draw_accessible(
                &mut app,
                &ctx,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            draw_accessible(
                &mut app,
                &ctx,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
        }
        assert_eq!(app.current_label(), "EN words");
        assert!(!app.chooser_open);
        assert_eq!(app.chooser_preview, None);
    }

    #[test]
    fn chooser_filter_limits_preview_and_actions_to_matching_lessons() {
        let mut app = test_app(test_path());
        app.show_keyboard = false;
        app.selected_mode = TrainingMode::Lessons;
        app.content_language = ContentLanguage::English;
        app.chooser_open = true;
        app.chooser_filter = "words".into();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        assert!(
            nodes
                .iter()
                .any(|(_, node)| node.label() == Some("2. EN words"))
        );
        let choose = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Выбрать…"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(choose)]);
        assert_eq!(app.current_label(), "EN words");
        app.chooser_open = true;
        app.chooser_filter = "no matching lesson".into();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        assert!(
            !nodes
                .iter()
                .any(|(_, node)| node.label() == Some("Выбрать…"))
        );
        for label in ["Изменить выбранный урок", "Экспорт урока…"]
        {
            assert!(
                nodes
                    .iter()
                    .find(|(_, node)| node.label() == Some(label))
                    .unwrap()
                    .1
                    .is_disabled()
            );
        }
        assert_eq!(app.current_label(), "EN words");
    }

    #[test]
    fn obsolete_lesson_selection_falls_back_and_starts_training() {
        let mut app = test_app(test_path());
        app.selected_mode = TrainingMode::Lessons;
        app.content_language = ContentLanguage::English;
        app.selected_lessons[1] = Some("obsolete.bundled.lesson".into());
        assert_eq!(app.current_index(), 0);
        assert_eq!(app.current_label(), "EN home row");
        app.start();
        assert!(app.session.is_some());
        assert_eq!(app.session_text, "asdf jkl;");
    }

    #[test]
    fn chooser_edits_the_previewed_lesson_without_selecting_it() {
        let root = test_path();
        let users = UserStore::load_database(root.with_extension("sqlite"), &root).unwrap();
        let mut database = users.database().unwrap().unwrap();
        let lesson = |id: &str, text: &str| stamina_data::JsonLesson {
            version: 1,
            id: id.into(),
            title: id.into(),
            language: "ru".into(),
            description: Some(format!("Description {id}")),
            text: text.into(),
        };
        database
            .save_lesson(&lesson("first", "first text"), true)
            .unwrap();
        database
            .save_lesson(&lesson("second", "second text"), true)
            .unwrap();
        let lessons = database.list_lessons().unwrap();
        drop(database);
        let mut app = test_app(test_path());
        app.users = users;
        app.show_keyboard = false;
        app.selected_mode = TrainingMode::Lessons;
        app.catalog.set_stored_lessons(lessons);
        app.selected_lessons[0] = Some("first".into());
        app.chooser_open = true;
        app.chooser_preview = Some(1);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let edit = nodes
            .iter()
            .find(|(_, n)| n.label() == Some(localization::tr("edit-lesson").as_str()))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(edit)]);
        let editor = app.lesson_editor.as_ref().unwrap();
        assert_eq!(editor.lesson.id, "second");
        assert_eq!(
            editor.lesson.description.as_deref(),
            Some("Description second")
        );
        assert_eq!(app.selected_lessons[0].as_deref(), Some("first"));
    }

    #[test]
    fn accessible_lesson_chooser_shows_and_clears_transfer_error() {
        let mut app = test_app(test_path());
        app.selected_mode = TrainingMode::Lessons;
        app.chooser_open = true;
        app.show_keyboard = false;
        app.lesson_transfer_error = "Не удалось импортировать урок: неверный JSON".into();
        app.profile_error = "Не удалось загрузить профиль".into();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();

        let initial = draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        assert!(initial.iter().chain(nodes.iter()).any(|(_, node)| {
            node.value() == Some("Не удалось импортировать урок: неверный JSON")
        }));
        let clear = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Очистить сообщение"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(clear)]);

        assert!(app.lesson_transfer_error.is_empty());
        assert_eq!(app.profile_error, "Не удалось загрузить профиль");
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        assert!(
            !nodes
                .iter()
                .any(|(_, node)| node.value()
                    == Some("Не удалось импортировать урок: неверный JSON"))
        );
    }

    #[test]
    fn phrase_chooser_does_not_show_lesson_transfer_errors() {
        let mut app = test_app(test_path());
        app.selected_mode = TrainingMode::Phrases;
        app.chooser_open = true;
        app.show_keyboard = false;
        app.lesson_transfer_error = "Ошибка урока".into();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let first = draw_accessible(&mut app, &ctx, vec![]);
        let second = draw_accessible(&mut app, &ctx, vec![]);
        assert!(
            !first
                .iter()
                .chain(second.iter())
                .any(|(_, node)| node.value() == Some("Ошибка урока"))
        );
        assert_eq!(app.lesson_transfer_error, "Ошибка урока");
    }

    #[test]
    fn accessible_lesson_refresh_shows_errors_and_keeps_selection() {
        let root = test_path().with_extension("");
        fs::create_dir_all(&root).unwrap();
        let file = |id: &str| {
            format!(r#"{{"version":1,"id":"{id}","title":"{id}","language":"en","text":"abc"}}"#)
        };
        fs::write(root.join("b.json"), file("b")).unwrap();
        let mut app = test_app(test_path());
        app.catalog
            .set_lesson_roots(vec![root.clone(), root.join("user")]);
        app.selected_mode = TrainingMode::Lessons;
        app.content_language = ContentLanguage::English;
        app.chooser_open = true;
        app.lesson_transfer_error = "Старая ошибка".into();
        app.show_keyboard = false;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let refresh = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Обновить список уроков"))
            .unwrap()
            .0;
        fs::write(root.join("a.json"), file("a")).unwrap();
        fs::write(root.join("bad.json"), "{").unwrap();
        draw_accessible(&mut app, &ctx, vec![accessible_click(refresh)]);
        assert!(app.lesson_transfer_error.is_empty());
        assert_eq!(app.current_label(), "b");
        assert!(app.catalog.lesson_diagnostics().contains("bad.json"));
        draw_accessible(&mut app, &ctx, vec![]);
        assert_eq!(app.catalog.lessons(ContentLanguage::English).len(), 2);
        fs::write(root.join("bad.json"), file("bad")).unwrap();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let refresh = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Обновить список уроков"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(refresh)]);
        assert!(app.catalog.lesson_diagnostics().is_empty());
        assert_eq!(app.catalog.lessons(ContentLanguage::English).len(), 3);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sqlite_chooser_shows_file_error_until_successful_refresh() {
        let root = test_path().with_extension("sqlite-chooser-diagnostics");
        let lesson_dir = root.join("lessons");
        fs::create_dir_all(&lesson_dir).unwrap();
        let broken = lesson_dir.join("broken.json");
        fs::write(&broken, "{").unwrap();
        let mut app = database_test_app(root.join("profiles.sqlite3"));
        let mut db = app.users.database().unwrap().unwrap();
        let saved = stamina_data::JsonLesson {
            version: 1,
            id: "saved".into(),
            title: "Saved".into(),
            language: "en".into(),
            description: None,
            text: "abc".into(),
        };
        db.create_user_lesson(&saved).unwrap();
        app.catalog.set_lesson_roots(vec![lesson_dir.clone()]);
        sync_catalog_with_database(&mut app.catalog, &mut db).unwrap();
        assert!(app.catalog.lesson_diagnostics().contains("broken.json"));
        assert_eq!(
            app.catalog.lessons(ContentLanguage::English)[0].name,
            "Saved"
        );
        drop(db);
        app.selected_mode = TrainingMode::Lessons;
        app.content_language = ContentLanguage::English;
        app.chooser_open = true;
        app.show_keyboard = false;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let initial = draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        assert!(initial.iter().chain(nodes.iter()).any(|(_, node)| {
            node.value()
                .is_some_and(|label| label.contains("broken.json"))
        }));
        fs::write(
            &broken,
            r#"{"version":1,"id":"fixed","title":"Fixed","language":"en","text":"abc"}"#,
        )
        .unwrap();
        let refresh = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Обновить список уроков"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(refresh)]);
        assert!(app.catalog.lesson_diagnostics().is_empty());
        assert_eq!(app.catalog.lessons(ContentLanguage::English).len(), 2);
        drop(app);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sqlite_refresh_keeps_displayed_lessons_if_database_cannot_open() {
        let root = test_path().with_extension("sqlite-refresh-error");
        fs::create_dir_all(&root).unwrap();
        let database_path = root.join("profiles.sqlite3");
        let mut app = database_test_app(database_path.clone());
        let saved = stamina_data::JsonLesson {
            version: 1,
            id: "saved".into(),
            title: "Saved".into(),
            language: "en".into(),
            description: None,
            text: "abc".into(),
        };
        app.catalog.set_stored_lessons(vec![(saved, false)]);
        fs::remove_file(&database_path).unwrap();
        fs::create_dir(&database_path).unwrap();
        app.selected_mode = TrainingMode::Lessons;
        app.content_language = ContentLanguage::English;
        app.chooser_open = true;
        app.show_keyboard = false;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let refresh = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Обновить список уроков"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(refresh)]);
        assert_eq!(
            app.catalog.lessons(ContentLanguage::English)[0].name,
            "Saved"
        );
        assert!(
            app.lesson_transfer_error
                .contains("Не удалось открыть базу уроков")
        );
        drop(app);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn refresh_after_lesson_removal_falls_back_and_recovers_selection() {
        let root = test_path().with_extension("");
        fs::create_dir_all(&root).unwrap();
        let lesson = |id: &str| {
            format!(r#"{{"version":1,"id":"{id}","title":"{id}","language":"en","text":"abc"}}"#)
        };
        fs::write(root.join("first.json"), lesson("first")).unwrap();
        fs::write(root.join("second.json"), lesson("second")).unwrap();
        let profile_path = test_path();
        let mut app = test_app(profile_path.clone());
        app.catalog.set_lesson_roots(vec![root.clone()]);
        app.selected_mode = TrainingMode::Lessons;
        app.content_language = ContentLanguage::English;
        app.select_content(1);
        fs::remove_file(root.join("second.json")).unwrap();
        app.catalog.refresh_lessons();
        assert_eq!(app.current_label(), "first");
        fs::write(root.join("second.json"), lesson("second")).unwrap();
        app.catalog.refresh_lessons();
        assert_eq!(app.current_label(), "second");
        app.start();
        app.type_input_char('a', 1);
        app.stop();
        app.accept_result();
        assert_eq!(app.users.active_records().len(), 1);
        fs::remove_file(profile_path).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn accessible_mode_menu_changes_mode_and_layout() {
        let mut app = test_app(test_path());
        app.show_keyboard = false;
        app.content_language = ContentLanguage::English;
        app.selected_mode = TrainingMode::Lessons;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let menu = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Режим"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(menu)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let phrases = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Фразы"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(phrases)]);
        assert_eq!(app.current_label(), "Cats nap.");
        assert!(app.selected_mode == TrainingMode::Phrases);
        draw_accessible(&mut app, &ctx, vec![accessible_click(menu)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let layout = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Раскладка"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(layout)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let russian = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Русская"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(russian)]);
        assert_eq!(app.current_label(), "Cats nap.");
        assert!(!app.english_layout);
    }

    #[test]
    fn accessible_lesson_language_menu_switches_courses_without_changing_interface() {
        let path = test_path();
        let mut app = test_app(path.clone());
        app.show_keyboard = false;
        app.catalog.set_lesson_roots(vec![
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../lessons"),
        ]);
        app.users.set_content_language("EN").unwrap();
        app.content_language = ContentLanguage::English;
        app.selected_mode = TrainingMode::Phrases;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let mode = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Режим"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(mode)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let language = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Язык текста"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(language)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let spanish = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Español"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(spanish)]);
        assert_eq!(app.language(), ContentLanguage::Spanish);
        assert!(app.selected_mode == TrainingMode::Lessons);
        assert!(
            app.catalog
                .lesson_id(app.language(), app.current_index())
                .unwrap()
                .starts_with("ktouch.es1.")
        );
        assert_eq!(app.users.active_profile().unwrap().interface_language, "RU");
        assert_eq!(
            UserStore::load_from(&path)
                .unwrap()
                .active_profile()
                .unwrap()
                .content_language,
            "ES"
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn interface_language_menu_preserves_session_and_reloads_profile() {
        let path = test_path();
        let mut app = test_app(path.clone());
        app.show_keyboard = false;
        app.start();
        let before = app.session_text.clone();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let options = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Опции"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(options)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let language = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Язык интерфейса"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(language)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let english = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("English"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(english)]);
        assert_eq!(app.session_text, before);
        assert!(app.session.is_some());
        assert!(app.english_layout);
        assert_eq!(app.content_language, ContentLanguage::Russian);
        assert_eq!(
            UserStore::load_from(path)
                .unwrap()
                .active_profile()
                .unwrap()
                .interface_language,
            "EN"
        );
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        assert!(nodes.iter().any(|(_, n)| n.label() == Some("Options")));
    }

    #[test]
    fn arabic_interface_selection_preserves_active_training() {
        let path = test_path();
        let mut app = test_app(path.clone());
        app.show_keyboard = false;
        app.start();
        app.type_input_char('a', 1);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let options = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Опции"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(options)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let language = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Язык интерфейса"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(language)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let arabic = localization::visual_text("العربية");
        let choice = nodes
            .iter()
            .find(|(_, n)| n.label() == Some(arabic.as_str()))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(choice)]);
        assert_eq!(app.users.active_profile().unwrap().interface_language, "AR");
        assert_eq!(app.users.active_profile().unwrap().content_language, "RU");
        assert_eq!(app.session.as_ref().unwrap().stats().correct, 1);
        assert!(app.english_layout);
        localization::set_language("RU");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn accessible_content_language_menu_saves_choice_and_locks_during_session() {
        let path = test_path();
        let mut app = test_app(path.clone());
        app.show_keyboard = false;
        app.selected_mode = TrainingMode::Lessons;
        app.chooser_open = true;
        app.chooser_preview = Some(1);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();

        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let mode = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Режим"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(mode)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let language = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Язык текста"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(language)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let english = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("English"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(english)]);

        assert_eq!(app.chooser_preview, None);
        assert_eq!(app.content_language, ContentLanguage::English);
        assert_eq!(app.users.active_profile().unwrap().content_language, "EN");
        assert_eq!(
            UserStore::load_from(path.clone())
                .unwrap()
                .active_profile()
                .unwrap()
                .content_language,
            "EN"
        );

        app.start();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let mode = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Режим"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(mode)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        if let Some(language) = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Язык текста"))
            .map(|(id, _)| *id)
        {
            draw_accessible(&mut app, &ctx, vec![accessible_click(language)]);
            let nodes = draw_accessible(&mut app, &ctx, vec![]);
            if let Some(russian) = nodes
                .iter()
                .find(|(_, node)| node.label() == Some("Русский"))
                .map(|(id, _)| *id)
            {
                draw_accessible(&mut app, &ctx, vec![accessible_click(russian)]);
            }
        }
        assert_eq!(app.content_language, ContentLanguage::English);
        assert_eq!(app.users.active_profile().unwrap().content_language, "EN");
        assert!(app.session.is_some());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn accessible_profiles_create_select_and_delete() {
        let path = test_path();
        let mut app = test_app(path.clone());
        app.show_keyboard = false;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        placement_frame(&mut app, &ctx, egui::ViewportInfo::default());
        let original_id = app.users.active_profile_id().to_owned();
        let state = app.window_placement.as_mut().unwrap();
        state.main.rect.x = 222.0;
        state.dirty = true;
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let profiles = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Пользователи"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(profiles)]);
        assert!(app.profiles_open);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let manage = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Управление…"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(manage)]);
        app.profile_name_input = "Alice".into();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let create = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Создать"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(create)]);
        assert_eq!(app.users.active_name(), "Alice");
        let saved = UserStore::load_from(&path).unwrap();
        assert_eq!(
            saved
                .profiles()
                .iter()
                .find(|p| p.id == original_id)
                .unwrap()
                .window_geometry[MAIN_WINDOW]
                .rect
                .x,
            222.0
        );
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let back = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Назад к выбору"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(back)]);
        assert!(app.profiles_open);
        app.profiles_open = true;
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let original = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Пользователь"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(original)]);
        assert_eq!(app.users.active_name(), "Пользователь");
        app.profiles_open = true;
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let manage = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Управление…"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(manage)]);
        assert!(!app.profiles_open && app.profile_management_open);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        assert!(
            nodes
                .iter()
                .any(|(_, n)| n.label().is_some_and(|label| label.contains("Alice")))
        );
        app.profile_management_target = app
            .users
            .profiles()
            .iter()
            .find(|profile| profile.name == "Alice")
            .unwrap()
            .id
            .clone();
        app.profile_name_input = "Alice Updated".into();
        let rename = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Переименовать"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(rename)]);
        assert_eq!(app.users.active_name(), "Пользователь");
        assert_eq!(
            app.users
                .profiles()
                .iter()
                .find(|profile| profile.id == app.profile_management_target)
                .unwrap()
                .name,
            "Alice Updated"
        );
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let delete = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Удалить выбранный профиль"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(delete)]);
        assert_eq!(app.users.profiles().len(), 2);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let cancel = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Отмена"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(cancel)]);
        assert_eq!(app.users.profiles().len(), 2);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let delete = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Удалить выбранный профиль"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(delete)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let confirm = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Удалить"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(confirm)]);
        assert_eq!(app.users.active_name(), "Пользователь");
        assert_eq!(UserStore::load_from(&path).unwrap().profiles().len(), 1);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn accessible_profiles_validate_and_rename() {
        let path = test_path();
        let mut app = test_app(path.clone());
        app.show_keyboard = false;
        app.profiles_open = true;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let manage = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Управление…"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(manage)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let create = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Создать"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(create)]);
        assert!(!app.profile_error.is_empty());
        app.profile_name_input = "Renamed".into();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let rename = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Переименовать"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(rename)]);
        assert_eq!(app.users.active_name(), "Renamed");
        assert!(app.profile_error.is_empty());
        assert_eq!(
            UserStore::load_from(&path).unwrap().active_name(),
            "Renamed"
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn keyboard_settings_menu_changes_fingers_for_both_layouts() {
        let path = test_path();
        let mut app = test_app(path.clone());
        app.show_keyboard = false;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let options = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Опции"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(options)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let settings = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Клавиатуры"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(settings)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let alternate = nodes
            .iter()
            .find(|(_, n)| {
                n.label() == Some(localization::tr("keyboard_manager.alternate").as_str())
            })
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(alternate)]);
        for layout in [
            keyboard::KeyboardLayout::Russian,
            keyboard::KeyboardLayout::English,
        ] {
            assert_eq!(
                keyboard::active_fingers(
                    &app.keyboard_manager.schema,
                    layout,
                    &app.keyboard_manager.assignments(),
                    Some('4')
                ),
                vec![2]
            );
            assert_eq!(
                keyboard::active_fingers(
                    &app.keyboard_manager.schema,
                    layout,
                    &app.keyboard_manager.assignments(),
                    Some('6')
                ),
                vec![3]
            );
        }
        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir_all(path.with_extension("keyboards"));
    }

    #[test]
    fn accessible_keyboard_option_saves_visibility() {
        let settings = test_path().with_extension("txt");
        let mut app = test_app(test_path());
        app.show_keyboard = false;
        app.keyboard_setting_path = Some(settings.clone());
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let options = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Опции"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(options)]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let keyboard = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Показывать клавиатуру"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(keyboard)]);
        assert!(app.show_keyboard);
        assert!(load_keyboard_setting_from(Some(&settings)));
        fs::remove_file(settings).unwrap();
    }

    #[test]
    fn accessible_progress_opens_current_profile_history() {
        let mut app = test_app(test_path());
        app.show_keyboard = false;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let progress = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Прогресс"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(progress)]);
        assert!(app.progress_open);
        draw_accessible(&mut app, &ctx, vec![]);
        assert_eq!(app.users.active_name(), "Пользователь");
    }

    #[test]
    fn accessible_result_next_and_retry_start_expected_lesson() {
        let path = test_path();
        let mut app = test_app(path.clone());
        app.show_keyboard = false;
        app.content_language = ContentLanguage::English;
        app.selected_mode = TrainingMode::Lessons;
        app.start();
        for ch in app.session_text.clone().chars() {
            app.type_input_char(ch, 0);
        }
        app.open_stopped_result();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let next = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Далее"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(next)]);
        assert_eq!(app.current_label(), "EN words");
        assert!(!app.result_open);
        assert_eq!(
            app.session.as_ref().unwrap().snapshot(0).state,
            SessionState::Ready
        );
        app.stop();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let retry = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Повторить"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(retry)]);
        assert!(!app.result_open);
        assert_eq!(app.current_label(), "EN words");
        assert_eq!(
            app.session.as_ref().unwrap().snapshot(0).state,
            SessionState::Ready
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn accessible_result_close_preserves_record() {
        let path = test_path();
        let mut app = test_app(path.clone());
        app.show_keyboard = false;
        app.start();
        app.type_input_char('a', 0);
        app.stop();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        draw_accessible(&mut app, &ctx, vec![]);
        let nodes = draw_accessible(&mut app, &ctx, vec![]);
        let close = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Закрыть"))
            .unwrap()
            .0;
        draw_accessible(&mut app, &ctx, vec![accessible_click(close)]);
        assert!(!app.result_open);
        assert_eq!(
            UserStore::load_from(&path).unwrap().active_records().len(),
            1
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn failure_to_save_result_is_reported() {
        let blocker = test_path();
        fs::write(&blocker, "not a directory").unwrap();
        let mut app = test_app(blocker.join("profiles.json"));
        app.start();
        app.type_input_char('a', 0);
        app.stop();
        app.accept_result();
        assert!(app.profile_error.contains("Не удалось сохранить результат"));
        assert!(!app.result_recorded);
        assert!(app.result_open);
        fs::remove_file(&blocker).unwrap();
        fs::create_dir(&blocker).unwrap();
        assert!(app.accept_result());
        assert_eq!(app.users.active_records().len(), 1);
        fs::remove_file(blocker.join("profiles.json")).unwrap();
        fs::remove_dir(blocker).unwrap();
    }

    #[test]
    fn russian_and_english_phrases_continue_in_one_session() {
        for (first, second) in [("аб ", "вг "), ("ab ", "cd ")] {
            let phrases = vec![
                Exercise {
                    name: "1".into(),
                    text: first.into(),
                },
                Exercise {
                    name: "2".into(),
                    text: second.into(),
                },
            ];
            let mut session = Session::new(first);
            let mut index = 0;
            let mut sequence = generated_modes::PhraseSequence::new(2, 0, 1);
            let chars: Vec<_> = first.chars().collect();
            for ch in &chars[..chars.len() - 1] {
                assert_eq!(session.type_char(*ch, 100), Keystroke::Correct);
            }
            let last = *chars.last().unwrap();
            assert_eq!(
                append_next_phrase(&mut session, &phrases, &mut sequence, &mut index, last, 200),
                Some(second.into())
            );
            assert_eq!(session.type_char(last, 200), Keystroke::Correct);
            assert_eq!(session.snapshot(200).state, SessionState::Running);
            assert_eq!(index, 1);
            for ch in second.chars() {
                assert_eq!(session.type_char(ch, 300), Keystroke::Correct);
            }
            assert_eq!(session.snapshot(300).state, SessionState::Stopped);
            assert_eq!(
                session.stats().correct,
                first.chars().count() + second.chars().count()
            );
        }
    }

    #[test]
    fn chosen_phrase_starts_each_language_sequence_and_cycles_without_stopping() {
        for phrases_text in [["а1 ", "б2 ", "в3 "], ["a1 ", "b2 ", "c3 "]] {
            let phrases: Vec<_> = phrases_text
                .iter()
                .enumerate()
                .map(|(index, text)| Exercise {
                    name: index.to_string(),
                    text: (*text).into(),
                })
                .collect();
            let start = 2;
            let mut current = start;
            let mut sequence = generated_modes::PhraseSequence::new(phrases.len(), start, 73);
            let mut session = Session::new(phrases[current].text.clone());
            let mut seen = vec![current];

            for _ in 0..5 {
                let chars: Vec<_> = phrases[current].text.chars().collect();
                for (position, ch) in chars.iter().enumerate() {
                    if position + 1 == chars.len() {
                        let next_text = append_next_phrase(
                            &mut session,
                            &phrases,
                            &mut sequence,
                            &mut current,
                            *ch,
                            100,
                        )
                        .expect("phrase source should append at each boundary");
                        seen.push(current);
                        assert_eq!(next_text, phrases[current].text);
                    }
                    assert_eq!(session.type_char(*ch, 100), Keystroke::Correct);
                }
            }
            assert_eq!(session.snapshot(100).state, SessionState::Running);
            for cycle in seen.chunks(3) {
                let mut cycle = cycle.to_vec();
                cycle.sort_unstable();
                assert_eq!(cycle, vec![0, 1, 2]);
            }
        }
    }

    #[test]
    fn profile_json_roundtrips_between_database_apps_and_rejects_duplicate() {
        let root = test_path().with_extension("profile-transfer");
        fs::create_dir_all(&root).unwrap();
        let mut source = database_test_app(root.join("source.sqlite3"));
        let source_id = source.users.active_profile_id().to_owned();
        source.users.rename(&source_id, "Transferred").unwrap();
        source.users.set_content_language("EN").unwrap();
        source.users.set_window_scale(MAIN_WINDOW, 1.5).unwrap();
        source.users.set_window_scale(KEYBOARD_WINDOW, 0.7).unwrap();
        let profile_path = root.join("profile.json");
        source.export_profile_to(&profile_path).unwrap();
        let mut expected = source.users.active_profile().unwrap().clone();
        expected.window_scales.insert(MAIN_WINDOW.into(), 1.5);
        expected.window_scales.insert(KEYBOARD_WINDOW.into(), 0.7);

        let mut destination = database_test_app(root.join("destination.sqlite3"));
        let previous = destination.users.active_profile_id().to_owned();
        destination.selected_mode = TrainingMode::ExternalText;
        destination.external_text = "abc".into();
        destination.start();
        destination.type_input_char('a', 1);
        destination.import_profile_from(&profile_path).unwrap();
        assert!(destination.session.is_none());
        assert!(destination.last_result.is_none());
        assert_eq!(
            destination
                .users
                .profiles()
                .iter()
                .find(|p| p.id == previous)
                .unwrap()
                .results
                .len(),
            1
        );
        assert_eq!(destination.users.active_profile(), Some(&expected));
        assert_eq!(destination.users.window_scale(MAIN_WINDOW).unwrap(), 1.5);
        assert_eq!(
            destination.users.window_scale(KEYBOARD_WINDOW).unwrap(),
            0.7
        );
        assert_eq!(
            database_test_app(root.join("destination.sqlite3"))
                .users
                .window_scale(MAIN_WINDOW)
                .unwrap(),
            1.5
        );
        assert_eq!(destination.content_language, ContentLanguage::English);
        assert!(destination.import_profile_from(&profile_path).is_err());
        assert_eq!(destination.users.profiles().len(), 2);
        let invalid_path = root.join("invalid-profile.json");
        fs::write(&invalid_path, b"not json").unwrap();
        assert!(destination.import_profile_from(&invalid_path).is_err());
        assert_eq!(destination.users.active_profile(), Some(&expected));
        assert_eq!(destination.content_language, ContentLanguage::English);

        drop(source);
        drop(destination);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn export_reads_window_scales_from_nonactive_sqlite_profile() {
        let root = test_path().with_extension("profile-export-scales");
        fs::create_dir_all(&root).unwrap();
        let mut app = database_test_app(root.join("profiles.sqlite3"));
        let active_id = app.users.active_profile_id().to_owned();
        let target_id = app.users.create("Export target").unwrap().id.clone();
        app.users.set_window_scale(MAIN_WINDOW, 2.25).unwrap();
        app.users.set_window_scale(KEYBOARD_WINDOW, 0.75).unwrap();
        app.users.select(&active_id).unwrap();

        let output = root.join("target-profile.json");
        app.export_profile_id_to(&target_id, &output).unwrap();
        let (exported, scales) =
            storage_transfer::import_profile_json_with_window_scales(&output).unwrap();
        assert_eq!(exported.name, "Export target");
        assert_eq!(scales.get(MAIN_WINDOW), Some(&2.25));
        assert_eq!(scales.get(KEYBOARD_WINDOW), Some(&0.75));
        assert_eq!(app.users.active_profile_id(), active_id);
        drop(app);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deleting_active_profile_syncs_new_profile_settings() {
        let root = test_path().with_extension("profile-delete-active");
        fs::create_dir_all(&root).unwrap();
        let mut app = database_test_app(root.join("profiles.sqlite3"));
        let old_id = app.users.active_profile_id().to_owned();
        let replacement_id = app.users.create("Replacement").unwrap().id.clone();
        app.users.set_content_language("EN").unwrap();
        app.users.set_interface_language("EN").unwrap();
        app.users.select(&old_id).unwrap();

        app.delete_profile(&old_id).unwrap();
        assert_eq!(app.users.active_profile_id(), replacement_id);
        assert_eq!(app.content_language, ContentLanguage::English);
        assert_eq!(app.users.active_profile().unwrap().interface_language, "EN");
        drop(app);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deleting_active_profile_clears_its_session_and_result() {
        let root = test_path().with_extension("profile-delete-state");
        fs::create_dir_all(&root).unwrap();
        let mut app = database_test_app(root.join("profiles.sqlite3"));
        let old_id = app.users.active_profile_id().to_owned();
        app.users.create("Replacement").unwrap();
        app.users.select(&old_id).unwrap();
        app.session = Some(Session::new("unfinished"));
        app.last_result = Some(staminator_core::SessionStats {
            correct: 3,
            errors: 1,
            elapsed_ms: 1000,
            cpm: 180,
            error_percent: 25.0,
        });
        app.result_open = true;

        app.delete_profile(&old_id).unwrap();

        assert!(app.session.is_none());
        assert!(app.last_result.is_none());
        assert!(!app.result_open);
        drop(app);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn profile_management_and_delete_confirmation_block_session_input() {
        let path = test_path();
        let mut app = test_app(path.clone());
        app.start();
        let ctx = egui::Context::default();
        app.profile_management_open = true;
        app.handle_input_events(&ctx, vec![egui::Event::Text("a".into())]);
        assert_eq!(
            app.session
                .as_ref()
                .unwrap()
                .snapshot(app.now_ms())
                .position,
            0
        );

        app.profile_management_open = false;
        app.profile_delete_confirmation = Some(("profile-id".into(), "Profile".into()));
        app.handle_input_events(&ctx, vec![egui::Event::Text("a".into())]);
        assert_eq!(
            app.session
                .as_ref()
                .unwrap()
                .snapshot(app.now_ms())
                .position,
            0
        );
        let _ = fs::remove_file(path);
    }

    #[test]
    fn manual_session_reason_survives_database_restart_and_profile_export() {
        let root = test_path().with_extension("reason-transfer");
        fs::create_dir_all(&root).unwrap();
        let database_path = root.join("profile.sqlite3");
        let mut app = database_test_app(database_path.clone());
        app.selected_mode = TrainingMode::ExternalText;
        app.external_text = "ab".into();
        app.external_path = Some(PathBuf::from("example.txt"));
        app.start();
        app.type_input_char('a', 100);
        app.stop();
        assert!(app.accept_result());
        let profile = root.join("profile.json");
        app.export_profile_to(&profile).unwrap();
        assert_eq!(
            storage_transfer::import_profile_json(&profile)
                .unwrap()
                .results[0]
                .stop_reason,
            "manual"
        );
        let reopened = UserStore::load_database(database_path, &root.join("missing.json")).unwrap();
        assert_eq!(reopened.active_records()[0].stop_reason, "manual");
        app.start();
        app.type_input_char('a', 100);
        app.type_input_char('b', 200);
        app.open_stopped_result();
        assert!(app.accept_result());
        assert_eq!(app.users.active_records()[1].stop_reason, "completed");
        app.start();
        app.type_input_char('a', 0);
        app.check_time_limit(300_000);
        assert!(app.accept_result());
        assert_eq!(app.users.active_records()[2].stop_reason, "time_limit");
        drop(app);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn backup_restore_reloads_cached_sound_settings_for_same_profile_id() {
        use std::sync::{Mutex, OnceLock, mpsc};
        static TONE_SENDER: OnceLock<Mutex<Option<mpsc::Sender<SoundEvent>>>> = OnceLock::new();
        fn tone(event: SoundEvent) {
            if let Some(sender) = TONE_SENDER.get().unwrap().lock().unwrap().as_ref() {
                let _ = sender.send(event);
            }
        }

        let root = test_path().with_extension("restore-audio-cache");
        fs::create_dir_all(&root).unwrap();
        let mut app = database_test_app(root.join("profiles.sqlite3"));
        app.audio_resource_paths().ensure_directories().unwrap();
        let profile_id = app.users.active_profile_id().to_owned();
        let backup = root.join("sound-settings.sqlite3");
        app.export_backup_to(&backup).unwrap();
        app.users
            .set_audio_settings(user_store::AudioSettings {
                effects_enabled: false,
                ..Default::default()
            })
            .unwrap();
        app.play_sound = tone;
        app.play_event(SoundEvent::Start);
        assert_eq!(app.sound_profile_id, profile_id);
        assert!(app.sound_effects.is_some());

        let (sender, receiver) = mpsc::channel();
        *TONE_SENDER.get_or_init(|| Mutex::new(None)).lock().unwrap() = Some(sender);
        let safety = app.restore_backup_from(&backup).unwrap();
        assert_eq!(app.users.active_profile_id(), profile_id);
        assert!(app.sound_effects.is_none());
        assert!(app.sound_profile_id.is_empty());
        assert!(app.users.audio_settings().unwrap().effects_enabled);

        app.play_event(SoundEvent::Start);
        assert_eq!(
            receiver
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap(),
            SoundEvent::Start
        );
        *TONE_SENDER.get().unwrap().lock().unwrap() = None;

        drop(app);
        let _ = fs::remove_file(safety);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn restore_backup_loads_lessons_groups_settings_and_resets_session() {
        let root = test_path().with_extension("restore-backup");
        fs::create_dir_all(&root).unwrap();
        let mut source = database_test_app(root.join("source.sqlite3"));
        source.users.set_content_language("EN").unwrap();
        let mut database = source.users.database().unwrap().unwrap();
        let lesson = stamina_data::storage::LessonDocument {
            version: 1,
            id: "backup.lesson".into(),
            title: "Backup lesson".into(),
            language: "en".into(),
            description: None,
            text: "backup text".into(),
        };
        database.save_lesson(&lesson, true).unwrap();
        database
            .set_app_setting("lesson_group:backup.lesson", "Imported/From backup")
            .unwrap();
        database.set_app_setting("show_keyboard", "false").unwrap();
        let backup = root.join("backup.sqlite3");
        storage_transfer::export_database_backup(&database, &backup).unwrap();
        drop(database);

        let mut app = database_test_app(root.join("destination.sqlite3"));
        app.session = Some(Session::new("stale session"));
        app.result_open = true;
        let safety = app.restore_backup_from(&backup).unwrap();

        assert!(safety.is_file());
        assert!(app.session.is_none());
        assert!(!app.result_open);
        assert!(!app.show_keyboard);
        assert_eq!(app.content_language, ContentLanguage::English);
        assert_eq!(
            app.catalog
                .lesson_groups()
                .get("backup.lesson")
                .map(String::as_str),
            Some("Imported/From backup")
        );
        assert_eq!(
            app.catalog.lessons(ContentLanguage::English)[0].name,
            "Imported/From backup / Backup lesson"
        );

        drop(source);
        drop(app);
        fs::remove_dir_all(root).unwrap();
    }
}
