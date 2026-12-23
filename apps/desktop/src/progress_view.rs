use chrono::TimeZone;
use egui::{Align, Color32, Context, FontId, Grid, Pos2, Rect, RichText, Stroke, Vec2, Window};

use crate::localization::tr;

/// Shows saved results for the selected profile. Records are expected in save order;
/// the newest 100 are plotted from oldest to newest.
pub fn show(
    ctx: &Context,
    profile: &str,
    records: &[crate::user_store::ResultRecord],
    open: &mut bool,
) {
    Window::new(tr("progress.title"))
        .open(open)
        .default_width(620.0)
        .default_height(540.0)
        .resizable(true)
        .show(ctx, |ui| {
            crate::ui_style::apply(ui);
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.heading(crate::localization::format(
                    "progress.profile_results",
                    &staminator_core::FormatArgs::new().insert("profile", profile),
                ));
                ui.add_space(12.0);

                let recent: Vec<_> = records.iter().rev().take(100).collect();
                if recent.is_empty() {
                    ui.centered_and_justified(|ui| {
                        ui.label(tr("progress.empty"));
                    });
                    return;
                }

                let mut chronological = recent;
                chronological.reverse();
                ui.heading(tr("progress.speed_chart_title"));
                draw_chart(
                    ui,
                    &chronological
                        .iter()
                        .map(|r| r.cpm as f32)
                        .collect::<Vec<_>>(),
                );
                ui.add_space(8.0);
                show_recent_history(ui, &chronological);
            });
        });
}

fn show_recent_history(ui: &mut egui::Ui, chronological: &[&crate::user_store::ResultRecord]) {
    ui.heading(tr("progress.recent_sessions"));
    ui.add_space(4.0);
    if ui.available_width() < 720.0 {
        for record in chronological.iter().rev() {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(format_record_date(record)).strong());
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!(
                        "{}: {}",
                        tr("progress.column.mode"),
                        display_mode(&record.mode)
                    ));
                    ui.label(format!(
                        "{}: {}",
                        tr("progress.column.layout"),
                        display_layout(&record.layout)
                    ));
                });
                ui.label(format!(
                    "{}: {}",
                    tr("progress.column.exercise"),
                    record.exercise
                ));
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!(
                        "{}: {}",
                        tr("progress.column.speed"),
                        crate::localization::format(
                            "unit.characters_per_minute",
                            &staminator_core::FormatArgs::new().insert("value", record.cpm),
                        )
                    ));
                    ui.label(format!(
                        "{}: {}",
                        tr("progress.column.errors"),
                        format_record_errors(record)
                    ));
                });
            });
            ui.add_space(4.0);
        }
    } else {
        Grid::new("progress_recent_records")
            .striped(true)
            .num_columns(6)
            .spacing([10.0, 5.0])
            .show(ui, |ui| {
                for title in [
                    tr("progress.column.date"),
                    tr("progress.column.mode"),
                    tr("progress.column.layout"),
                    tr("progress.column.exercise"),
                    tr("progress.column.speed"),
                    tr("progress.column.errors"),
                ] {
                    ui.label(RichText::new(title).strong());
                }
                ui.end_row();
                for record in chronological.iter().rev() {
                    let date = format_record_date(record);
                    ui.label(date);
                    ui.label(display_mode(&record.mode));
                    ui.label(display_layout(&record.layout));
                    ui.label(record.exercise.chars().take(42).collect::<String>());
                    ui.label(crate::localization::format(
                        "unit.characters_per_minute",
                        &staminator_core::FormatArgs::new().insert("value", record.cpm),
                    ));
                    ui.label(format_record_errors(record));
                    ui.end_row();
                }
            });
    }
}

fn display_mode(value: &str) -> String {
    if value == "legacy.stamina" {
        return "—".into();
    }
    let key = match value {
        "Уроки" | "mode.lessons" => "mode.lessons",
        "Фразы" | "mode.phrases" => "mode.phrases",
        "Буквы из фраз" | "mode.letters" => "mode.letters",
        "Все клавиши" | "mode.all-keys" => "mode.all-keys",
        "Внешний текст" | "mode.external" => "mode.external",
        _ => return value.to_owned(),
    };
    tr(key)
}

fn format_record_date(record: &crate::user_store::ResultRecord) -> String {
    if record.mode != "legacy.stamina" {
        return format_timestamp(record.timestamp);
    }
    i64::try_from(record.timestamp)
        .ok()
        .and_then(|timestamp| chrono::Utc.timestamp_opt(timestamp, 0).single())
        .map(|date| date.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "—".into())
}

fn format_record_errors(record: &crate::user_store::ResultRecord) -> String {
    if record.mode == "legacy.stamina" {
        format!("— ({:.1}%)", record.error_percent)
    } else {
        format!("{} ({:.1}%)", record.errors, record.error_percent)
    }
}

fn display_layout(value: &str) -> String {
    match value {
        "Русская" | "layout.ru" => tr("layout-russian"),
        "English" | "layout.en" => "English".to_owned(),
        _ => value.to_owned(),
    }
}

fn format_timestamp(timestamp: u64) -> String {
    let Ok(timestamp) = i64::try_from(timestamp) else {
        return "—".into();
    };
    let Some(date) = chrono::Local.timestamp_opt(timestamp, 0).single() else {
        return "—".into();
    };
    localized_datetime(&date).unwrap_or_else(|| date.format("%Y-%m-%d %H:%M").to_string())
}

#[cfg(windows)]
fn localized_datetime(date: &chrono::DateTime<chrono::Local>) -> Option<String> {
    use chrono::{Datelike, Timelike};
    use windows_sys::Win32::{
        Foundation::SYSTEMTIME,
        Globalization::{GetDateFormatEx, GetTimeFormatEx, TIME_NOSECONDS},
    };
    let time = SYSTEMTIME {
        wYear: date.year().try_into().ok()?,
        wMonth: date.month() as u16,
        wDayOfWeek: date.weekday().num_days_from_sunday() as u16,
        wDay: date.day() as u16,
        wHour: date.hour() as u16,
        wMinute: date.minute() as u16,
        wSecond: date.second() as u16,
        wMilliseconds: 0,
    };
    let mut day = [0u16; 128];
    let mut clock = [0u16; 128];
    // SAFETY: SYSTEMTIME and output buffers are valid for the stated lengths; null selects user defaults.
    let (day_len, clock_len) = unsafe {
        (
            GetDateFormatEx(
                std::ptr::null(),
                0,
                &time,
                std::ptr::null(),
                day.as_mut_ptr(),
                day.len() as i32,
                std::ptr::null(),
            ),
            GetTimeFormatEx(
                std::ptr::null(),
                TIME_NOSECONDS,
                &time,
                std::ptr::null(),
                clock.as_mut_ptr(),
                clock.len() as i32,
            ),
        )
    };
    if day_len <= 1 || clock_len <= 1 {
        return None;
    }
    Some(format!(
        "{} {}",
        String::from_utf16_lossy(&day[..day_len as usize - 1]),
        String::from_utf16_lossy(&clock[..clock_len as usize - 1])
    ))
}

#[cfg(not(windows))]
fn localized_datetime(_date: &chrono::DateTime<chrono::Local>) -> Option<String> {
    None
}

fn draw_chart(ui: &mut egui::Ui, values: &[f32]) {
    let desired = Vec2::new(ui.available_width().max(200.0), 96.0);
    let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
    let painter = ui.painter_at(rect);
    let plot = Rect::from_min_max(
        Pos2::new(rect.left() + 42.0, rect.top() + 8.0),
        Pos2::new(rect.right() - 12.0, rect.bottom() - 22.0),
    );
    let max = values.iter().copied().fold(0.0_f32, f32::max).max(10.0);
    let step = (max / 4.0).ceil().max(1.0);
    for i in 0..=4 {
        let value = step * i as f32;
        let y = plot.bottom() - (value / (step * 4.0)) * plot.height();
        painter.line_segment(
            [Pos2::new(plot.left(), y), Pos2::new(plot.right(), y)],
            Stroke::new(1.0, Color32::from_gray(65)),
        );
        painter.text(
            Pos2::new(plot.left() - 6.0, y),
            egui::Align2::RIGHT_CENTER,
            format!("{value:.0}"),
            FontId::proportional(10.0),
            ui.visuals().text_color(),
        );
    }

    let points: Vec<Pos2> = values
        .iter()
        .enumerate()
        .map(|(i, value)| {
            let x = if values.len() <= 1 {
                plot.center().x
            } else {
                plot.left() + i as f32 / (values.len() - 1) as f32 * plot.width()
            };
            let y = plot.bottom() - value.max(0.0) / (step * 4.0) * plot.height();
            Pos2::new(x, y)
        })
        .collect();
    if points.len() == 1 {
        painter.circle_filled(points[0], 3.0, Color32::from_rgb(90, 190, 245));
    } else {
        painter.add(egui::Shape::line(
            points,
            Stroke::new(2.0, Color32::from_rgb(90, 190, 245)),
        ));
    }
    painter.line_segment(
        [plot.left_bottom(), plot.right_bottom()],
        Stroke::new(1.0, ui.visuals().widgets.noninteractive.fg_stroke.color),
    );
    ui.with_layout(egui::Layout::left_to_right(Align::Min), |ui| {
        ui.add_space(plot.left() - rect.left());
        ui.label(
            RichText::new(crate::localization::format(
                "progress.chart_session_count",
                &staminator_core::FormatArgs::new().count(values.len() as i64),
            ))
            .small(),
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_handles_out_of_range_and_uses_local_time() {
        assert_eq!(format_timestamp(u64::MAX), "—");
        let rendered = format_timestamp(1_700_000_000);
        assert_ne!(rendered, "—");
        assert!(rendered.chars().any(|c| c.is_ascii_digit()));
    }

    #[test]
    fn history_translates_known_values_and_preserves_custom_values() {
        crate::localization::set_language("EN");
        assert_eq!(display_mode("Фразы"), "Phrases");
        assert_eq!(display_mode("mode.lessons"), "Lessons");
        assert_eq!(display_mode("custom"), "custom");
        assert_eq!(display_layout("Русская"), "Russian");
        assert_eq!(display_layout("custom"), "custom");
        crate::localization::set_language("RU");
    }

    fn render(records: &[crate::user_store::ResultRecord]) -> String {
        render_at_size(records, Vec2::new(1000.0, 900.0))
    }

    fn render_at_size(records: &[crate::user_store::ResultRecord], size: Vec2) -> String {
        render_at_size_for_profile(records, size, "Тестовый профиль")
    }

    fn render_at_size_for_profile(
        records: &[crate::user_store::ResultRecord],
        size: Vec2,
        profile: &str,
    ) -> String {
        let ctx = Context::default();
        let mut open = true;
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
            ..Default::default()
        };
        let mut output = ctx.run_pass(input.clone(), |ctx| {
            ctx.root_ui(|_| show(ctx, profile, records, &mut open))
        });
        output.textures_delta.clear();
        let mut output = ctx.run_pass(input, |ctx| {
            ctx.root_ui(|_| show(ctx, profile, records, &mut open))
        });
        assert!(open);
        let shapes = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.job.text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        output.textures_delta.clear();
        shapes
    }

    fn render_recent_history_at_width(
        records: &[crate::user_store::ResultRecord],
        width: f32,
    ) -> String {
        let ctx = Context::default();
        let chronological: Vec<_> = records.iter().collect();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 800.0))),
            ..Default::default()
        };
        let mut output = ctx.run_pass(input.clone(), |ctx| {
            ctx.root_ui(|ui| show_recent_history(ui, &chronological));
        });
        output.textures_delta.clear();
        let mut output = ctx.run_pass(input, |ctx| {
            ctx.root_ui(|ui| show_recent_history(ui, &chronological));
        });
        let shapes = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.job.text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        output.textures_delta.clear();
        shapes
    }

    fn render_chart_zero_label_color(visuals: egui::Visuals) -> Color32 {
        let expected = visuals.text_color();
        let ctx = Context::default();
        ctx.set_visuals(visuals);
        let records = [record(1)];
        let mut open = true;
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 900.0))),
            ..Default::default()
        };
        let mut output = ctx.run_pass(input.clone(), |ctx| {
            ctx.root_ui(|_| show(ctx, "Theme profile", &records, &mut open));
        });
        output.textures_delta.clear();
        let mut output = ctx.run_pass(input, |ctx| {
            ctx.root_ui(|_| show(ctx, "Theme profile", &records, &mut open));
        });
        let color = output
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) if text.galley.job.text == "0" => {
                    Some(text.galley.job.sections[0].format.color)
                }
                _ => None,
            })
            .expect("chart should render its zero-axis label");
        output.textures_delta.clear();
        assert!(open);
        assert_eq!(color, expected);
        color
    }

    fn record(index: usize) -> crate::user_store::ResultRecord {
        crate::user_store::ResultRecord {
            timestamp: 1_700_000_000 + index as u64,
            mode: "Обычный".into(),
            layout: "Русская".into(),
            exercise: format!("Упражнение {index}"),
            correct: 100,
            errors: index as u64,
            elapsed_ms: 60_000,
            cpm: (40 + index) as f64,
            error_percent: 2.5,
            stop_reason: "unknown".into(),
        }
    }

    #[test]
    fn empty_history_has_profile_specific_empty_state() {
        let shapes = render(&[]);
        assert!(shapes.contains("Результаты профиля: Тестовый профиль"));
        assert!(shapes.contains("Для этого профиля пока нет сохранённых занятий."));
        assert!(!shapes.contains("Скорость по занятиям"));
        assert!(!shapes.contains("Последние занятия"));
        assert!(!shapes.contains("Упражнение 0"));
    }

    #[test]
    fn history_shows_latest_first_and_limits_chart_to_latest_hundred() {
        let records: Vec<_> = (0..102).map(record).collect();
        let shapes = render(&records);
        assert!(shapes.contains("Скорость по занятиям (знаков в минуту)"));
        assert!(shapes.contains("100 занятий"));
        assert!(shapes.contains("Упражнение 101"));
        assert!(shapes.contains("Упражнение 100"));
        assert!(shapes.find("Упражнение 101").unwrap() < shapes.find("Упражнение 100").unwrap());
        assert!(!shapes.lines().any(|line| line == "Упражнение 0"));
        assert!(shapes.contains("Упражнение"));
        assert!(shapes.contains("Раскладка"));
    }

    #[test]
    fn narrow_history_uses_compact_cards_with_labeled_session_details() {
        crate::localization::set_language("RU");
        let records = [record(7)];
        let shapes = render_recent_history_at_width(&records, 680.0);

        assert!(shapes.contains("Последние занятия"));
        assert!(shapes.contains("Режим: Обычный"));
        assert!(shapes.contains("Раскладка: Русская"), "{shapes}");
        assert!(shapes.contains("Упражнение: Упражнение 7"));
        assert!(shapes.contains("Скорость:"));
        assert!(shapes.contains("Ошибки: 7 (2.5%)"));
        assert!(!shapes.lines().any(|line| line == "Дата"));
    }

    #[test]
    fn narrow_history_keeps_long_unicode_profile_and_exercise_names_available() {
        crate::localization::set_language("RU");
        let profile = "Zoë_日本語_用户_".repeat(4);
        let exercise = "练习_日本語_áéí_".repeat(12);
        let mut session = record(8);
        session.exercise = exercise.clone();
        let shapes = render_at_size_for_profile(&[session], Vec2::new(680.0, 900.0), &profile);

        assert!(
            shapes.contains(&profile),
            "profile name was clipped: {shapes}"
        );
        assert!(
            shapes.contains(&exercise),
            "exercise text was clipped: {shapes}"
        );
        assert!(shapes.contains("Скорость:"));
        assert!(shapes.contains("Ошибки: 8 (2.5%)"));
    }

    #[test]
    fn chart_axis_labels_follow_light_and_dark_theme_text_colors() {
        let light = egui::Visuals::light();
        let dark = egui::Visuals::dark();
        let light_axis = render_chart_zero_label_color(light.clone());
        let dark_axis = render_chart_zero_label_color(dark.clone());

        assert_eq!(light_axis, light.text_color());
        assert_eq!(dark_axis, dark.text_color());
        assert_ne!(light_axis, dark_axis);
    }

    #[test]
    fn wide_history_uses_table_headers_and_session_values() {
        crate::localization::set_language("RU");
        let records = [record(7)];
        let shapes = render_recent_history_at_width(&records, 1400.0);

        assert!(shapes.contains("Последние занятия"));
        assert!(shapes.contains("Дата"), "{shapes}");
        assert!(shapes.lines().any(|line| line == "Режим"));
        assert!(shapes.lines().any(|line| line == "Раскладка"));
        assert!(shapes.contains("Упражнение 7"));
        assert!(shapes.contains("Обычный"));
    }

    #[test]
    fn imported_history_shows_date_only_and_unknown_fields_in_both_layouts() {
        crate::localization::set_language("RU");
        let mut legacy = record(7);
        legacy.mode = "legacy.stamina".into();
        // 2024-01-01 12:00 UTC; rendering must not depend on the local zone.
        legacy.timestamp = 1_704_110_400;
        legacy.errors = 42;
        legacy.error_percent = 1.5;
        assert_eq!(format_record_date(&legacy), "2024-01-01");
        assert_eq!(format_record_errors(&legacy), "— (1.5%)");
        assert_eq!(display_mode(&legacy.mode), "—");
        for width in [680.0, 1400.0] {
            let shapes = render_recent_history_at_width(&[legacy.clone()], width);
            assert!(shapes.contains("2024-01-01"), "{shapes}");
            assert!(shapes.contains("— (1.5%)"), "{shapes}");
            assert!(!shapes.contains("42 (1.5%)"), "{shapes}");
            assert!(!shapes.contains("legacy.stamina"), "{shapes}");
        }
        legacy.timestamp = u64::MAX;
        assert_eq!(format_record_date(&legacy), "—");
    }
}
