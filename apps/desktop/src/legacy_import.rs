//! Read-only inspection and explicit, batch-based import of an installation.
use crate::{
    content::{ContentCatalog, ContentLanguage, LegacyPhraseImport},
    legacy_hash, localization,
    user_store::UserStore,
};
use chrono::{NaiveDate, TimeZone, Utc};
use stamina_data::{
    legacy_content::{self, Content, Encoding},
    legacy_lessons, legacy_profiles,
    storage::{BackgroundImageSettings, Profile, ResultRecord},
};
use staminator_core::FormatArgs;
use std::{collections::HashSet, path::Path};

#[derive(Clone, Debug, PartialEq)]
pub struct Preview {
    pub content: legacy_content::Preview,
    pub profiles: Vec<legacy_profiles::Profile>,
    pub layouts_text: String,
}

pub fn inspect(root: &Path, encoding: Encoding) -> Result<Preview, String> {
    let content = legacy_content::inspect(root, encoding).map_err(|e| e.to_string())?;
    let bytes = std::fs::read(root.join("Layouts.ini")).map_err(|e| e.to_string())?;
    let layouts_text = legacy_content::decode(&bytes, encoding)
        .ok_or_else(|| localization::tr("stamina_import.invalid_encoding"))?;
    let profiles = match std::fs::metadata(root.join("Users")) {
        Ok(_) => legacy_profiles::inspect(root, &content.layouts, encoding)
            .map_err(|error| error.to_string())?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error.to_string()),
    };
    Ok(Preview {
        content,
        profiles,
        layouts_text,
    })
}

fn language(file: &legacy_content::ContentFile) -> Option<ContentLanguage> {
    // The primary language occupies the low ten bits of the Windows language
    // ID. This also handles keyboard variants and regional language IDs.
    let mut languages = Vec::new();
    for code in &file.layouts {
        let Ok(code) = u32::from_str_radix(code, 16) else {
            continue;
        };
        let id = code & 0x3ff;
        let current = match id {
            0x01 => ContentLanguage::Arabic,
            0x07 => ContentLanguage::German,
            0x09 => ContentLanguage::English,
            0x0a => ContentLanguage::Spanish,
            0x0c => ContentLanguage::French,
            0x10 => ContentLanguage::Italian,
            0x16 => ContentLanguage::Portuguese,
            0x19 => ContentLanguage::Russian,
            0x1f => ContentLanguage::Turkish,
            0x29 => ContentLanguage::Persian,
            _ => continue,
        };
        if !languages.contains(&current) {
            languages.push(current);
        }
    }
    // Some extensions are shared by keyboard layouts whose Windows primary
    // language differs, such as Canadian French (00001009). Prefer the file's
    // language extension only when one of the layout IDs corroborates it.
    let hint = match file.extension.to_ascii_lowercase().as_str() {
        "ru" => Some(ContentLanguage::Russian),
        "en" | "us" | "uk" => Some(ContentLanguage::English),
        "es" | "sp" => Some(ContentLanguage::Spanish),
        "ar" => Some(ContentLanguage::Arabic),
        "fr" => Some(ContentLanguage::French),
        "pt" | "po" | "br" => Some(ContentLanguage::Portuguese),
        "de" | "gr" => Some(ContentLanguage::German),
        "it" => Some(ContentLanguage::Italian),
        "tr" => Some(ContentLanguage::Turkish),
        "fa" => Some(ContentLanguage::Persian),
        _ => None,
    };
    if hint.is_some_and(|value| languages.contains(&value)) {
        hint
    } else if languages.len() == 1 {
        languages.first().copied()
    } else {
        None
    }
}

/// Report name conflicts before the user chooses whether to skip or copy.
pub fn lesson_name_conflict(users: &UserStore, file: &legacy_content::ContentFile) -> bool {
    let (Some(lang), Content::Lessons(records)) = (language(file), &file.content) else {
        return false;
    };
    let Ok(Some(database)) = users.database() else {
        return false;
    };
    let Ok(existing) = database.list_lessons() else {
        return false;
    };
    records
        .iter()
        .filter(|record| {
            matches!(record.kind, ' ' | '>')
                && !record.name.trim().is_empty()
                && record
                    .text
                    .as_deref()
                    .is_some_and(|text| !text.trim().is_empty())
        })
        .any(|record| {
            existing.iter().any(|(lesson, _)| {
                lesson.language.eq_ignore_ascii_case(lang.tag())
                    && lesson.title.to_lowercase() == record.name.to_lowercase()
            })
        })
}

/// The source is read again to reject a preview that has changed before commit.
pub struct Selection<'a> {
    pub files: &'a [usize],
    pub profiles: &'a [usize],
    pub copy_conflicts: bool,
}

pub fn check_destination(
    users: &UserStore,
    catalog: &ContentCatalog,
    root: &Path,
) -> Result<(), String> {
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let db_path = resolved_destination(users.storage_path())
        .ok_or_else(|| localization::tr("stamina_import.destination_unknown"))?;
    let phrase_inside = match catalog.user_phrase_root() {
        Some(path) => [path.to_owned(), path.join("ru"), path.join("en")]
            .iter()
            .try_fold(false, |inside, destination| {
                Ok::<_, String>(
                    inside
                        || resolved_destination(destination)
                            .ok_or_else(|| localization::tr("stamina_import.destination_unknown"))?
                            .starts_with(&root),
                )
            })?,
        None => false,
    };
    if db_path.starts_with(&root) || phrase_inside {
        return Err(localization::tr("stamina_import.destination_inside_source"));
    }
    Ok(())
}

pub fn commit(
    users: &mut UserStore,
    catalog: &mut ContentCatalog,
    preview: &Preview,
    root: &Path,
    encoding: Encoding,
    selection: Selection<'_>,
) -> Result<String, String> {
    let Selection {
        files: selected_files,
        profiles: selected_profiles,
        copy_conflicts,
    } = selection;
    if inspect(root, encoding)? != *preview {
        return Err(localization::tr("stamina_import.source_changed"));
    }
    check_destination(users, catalog, root)?;
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let mut seen_files = HashSet::new();
    let mut chosen = Vec::new();
    for &index in selected_files {
        if !seen_files.insert(index) {
            return Err(localization::tr("stamina_import.invalid_selection"));
        }
        chosen.push(
            preview
                .content
                .files
                .get(index)
                .ok_or_else(|| localization::tr("stamina_import.invalid_selection"))?,
        );
    }
    let mut seen_profiles = HashSet::new();
    let mut selected = Vec::new();
    for &index in selected_profiles {
        if !seen_profiles.insert(index) {
            return Err(localization::tr("stamina_import.invalid_selection"));
        }
        selected.push(
            preview
                .profiles
                .get(index)
                .ok_or_else(|| localization::tr("stamina_import.invalid_selection"))?,
        );
    }
    let identity_data = format!("{root:?}|{encoding:?}|{chosen:?}|{selected:?}");
    let base_identity = legacy_hash::digest(&[identity_data.as_bytes()]);
    let mut messages = Vec::new();
    let mut lesson_selection = Vec::new();
    let mut phrases = Vec::new();
    for file in &chosen {
        let Some(lang) = language(file) else {
            messages.push(localization::format(
                "stamina_import.unsupported_language",
                &FormatArgs::new().insert("path", file.path.display()),
            ));
            continue;
        };
        match &file.content {
            Content::Lessons(_) => lesson_selection.push(legacy_lessons::Selection {
                file,
                language: match lang {
                    ContentLanguage::Russian => legacy_lessons::Language::Russian,
                    ContentLanguage::English => legacy_lessons::Language::English,
                    ContentLanguage::Spanish => legacy_lessons::Language::Spanish,
                    ContentLanguage::Arabic => legacy_lessons::Language::Arabic,
                    ContentLanguage::French => legacy_lessons::Language::French,
                    ContentLanguage::Portuguese => legacy_lessons::Language::Portuguese,
                    ContentLanguage::German => legacy_lessons::Language::German,
                    ContentLanguage::Italian => legacy_lessons::Language::Italian,
                    ContentLanguage::Turkish => legacy_lessons::Language::Turkish,
                    ContentLanguage::Persian => legacy_lessons::Language::Persian,
                },
            }),
            Content::Phrases(data)
                if matches!(lang, ContentLanguage::Russian | ContentLanguage::English) =>
            {
                phrases.push((*file, lang, data));
            }
            Content::Phrases(_) => messages.push(localization::format(
                "stamina_import.unsupported_language",
                &FormatArgs::new().insert("path", file.path.display()),
            )),
        }
    }
    let mut prepared = legacy_lessons::prepare(&lesson_selection, |file, index| {
        let Content::Lessons(records) = &file.content else {
            unreachable!()
        };
        let record = &records[index];
        let occurrence = records[..index]
            .iter()
            .filter(|prior| *prior == record)
            .count();
        let source = format!("{root:?}|{:?}|{:?}", file.path, record);
        let id = legacy_hash::digest(&[source.as_bytes(), &occurrence.to_le_bytes()]);
        format!("stamina.{id}")
    })
    .map_err(|_| localization::tr("stamina_import.prepare_error"))?;
    let mut skipped = prepared.skipped.len();
    let mut previously_imported = false;
    let existing_documents = users
        .database()
        .map_err(|e| e.to_string())?
        .ok_or_else(|| localization::tr("stamina_import.database_unavailable"))?
        .list_lessons()
        .map_err(|e| e.to_string())?;
    let mut existing_lessons: HashSet<String> = existing_documents
        .iter()
        .map(|(lesson, _)| lesson.id.clone())
        .collect();
    let lesson_names: HashSet<(String, String)> = existing_documents
        .iter()
        .map(|(lesson, _)| (lesson.language.to_lowercase(), lesson.title.to_lowercase()))
        .collect();
    prepared.lessons.retain_mut(|lesson| {
        let name = (lesson.language.to_lowercase(), lesson.title.to_lowercase());
        previously_imported |= existing_lessons.contains(&lesson.id);
        if existing_lessons.contains(&lesson.id) || lesson_names.contains(&name) {
            if !copy_conflicts {
                skipped += 1;
                return false;
            }
            let base = lesson.id.clone();
            let mut suffix = 2;
            while existing_lessons.contains(&format!("{base}.{suffix}")) {
                suffix += 1;
            }
            lesson.id = format!("{base}.{suffix}");
        }
        existing_lessons.insert(lesson.id.clone());
        true
    });
    let mut names: HashSet<String> = users
        .profiles()
        .iter()
        .map(|p| p.name.to_lowercase())
        .collect();
    let mut existing_profiles: HashSet<String> =
        users.profiles().iter().map(|p| p.id.clone()).collect();
    let mut profiles = Vec::new();
    let mut settings = Vec::new();
    for source in &selected {
        let original = source.name.trim();
        if original.is_empty() {
            skipped += 1;
            continue;
        }
        let source_identity = format!("{root:?}|{source:?}");
        let base_id = format!(
            "stamina.{}",
            legacy_hash::digest(&[source_identity.as_bytes()])
        );
        let mut id = base_id.clone();
        if existing_profiles.contains(&id) {
            previously_imported = true;
            if !copy_conflicts {
                skipped += 1;
                continue;
            }
            let mut suffix = 2;
            while existing_profiles.contains(&format!("{base_id}.{suffix}")) {
                suffix += 1;
            }
            id = format!("{base_id}.{suffix}");
        }
        let mut name = original.to_owned();
        if names.contains(&name.to_lowercase()) {
            if !copy_conflicts {
                skipped += 1;
                continue;
            }
            let mut suffix = 2;
            loop {
                name = format!("{original} ({suffix})");
                if !names.contains(&name.to_lowercase()) {
                    break;
                }
                suffix += 1;
            }
        }
        names.insert(name.to_lowercase());
        existing_profiles.insert(id.clone());
        settings.push((
            id.clone(),
            "legacy_source_name".to_owned(),
            source.name.clone(),
        ));
        let mut results = Vec::new();
        for file in &source.progress {
            for record in file.records.iter().rev() {
                let date = NaiveDate::from_ymd_opt(record.year as i32, record.month, record.day);
                let Some(date) = date.and_then(|d| d.and_hms_opt(12, 0, 0)) else {
                    skipped += 1;
                    continue;
                };
                let timestamp = Utc.from_utc_datetime(&date).timestamp();
                if timestamp < 0 || record.seconds >= 60 || !(0.0..=100.0).contains(&record.errors)
                {
                    skipped += 1;
                    continue;
                }
                results.push(ResultRecord {
                    timestamp: timestamp as u64,
                    mode: "legacy.stamina".into(),
                    layout: format!("{} ({})", file.extension, file.layouts.join(", ")),
                    exercise: "—".into(),
                    correct: 0,
                    errors: 0,
                    elapsed_ms: (u64::from(record.minutes) * 60 + u64::from(record.seconds)) * 1000,
                    cpm: f64::from(record.speed),
                    error_percent: f64::from(record.errors),
                    stop_reason: "unknown".into(),
                });
            }
        }
        results.sort_by_key(|r| r.timestamp);
        if results.len() > 10_000 {
            return Err(localization::format(
                "stamina_import.too_many_results",
                &FormatArgs::new().insert("name", original),
            ));
        }
        if let Some(options) = &source.options {
            if let Some(enabled) = options.music_enabled {
                let audio = crate::user_store::AudioSettings {
                    music_enabled: enabled,
                    ..Default::default()
                };
                settings.push((
                    id.clone(),
                    "audio_settings".to_owned(),
                    serde_json::to_string(&audio).map_err(|e| e.to_string())?,
                ));
            }
            messages.push(localization::format(
                "stamina_import.options_partial",
                &FormatArgs::new().insert("name", original),
            ));
        }
        profiles.push(Profile {
            id,
            name,
            results,
            external_text: None,
            content_language: "RU".into(),
            interface_language: "RU".into(),
            background: BackgroundImageSettings::default(),
        });
    }
    if !prepared.lessons.is_empty() || !profiles.is_empty() {
        let applied_ids = format!(
            "{:?}|{:?}",
            prepared.lessons.iter().map(|l| &l.id).collect::<Vec<_>>(),
            profiles.iter().map(|p| &p.id).collect::<Vec<_>>()
        );
        let base_batch = legacy_hash::digest(&[base_identity.as_bytes(), applied_ids.as_bytes()]);
        let mut identity = base_batch.clone();
        if copy_conflicts {
            let db = users
                .database()
                .map_err(|e| e.to_string())?
                .ok_or_else(|| localization::tr("stamina_import.database_unavailable"))?;
            let mut suffix = 2_u64;
            while db
                .has_stamina_import(&identity)
                .map_err(|e| e.to_string())?
            {
                identity = legacy_hash::digest(&[base_batch.as_bytes(), &suffix.to_le_bytes()]);
                suffix += 1;
            }
        }
        let applied = users
            .import_stamina_batch(&identity, &profiles, &prepared.lessons, &settings)
            .map_err(|e| e.to_string())?;
        messages.push(if applied {
            localization::format(
                "stamina_import.imported_batch",
                &FormatArgs::new()
                    .insert("lessons", prepared.lessons.len())
                    .insert("profiles", profiles.len()),
            )
        } else {
            localization::tr("stamina_import.already_batch")
        });
    } else if previously_imported {
        messages.push(localization::tr("stamina_import.already_batch"));
    }
    for (file, lang, data) in phrases {
        let Some(caps) =
            stamina_data::legacy_phrases::parse_caps(&preview.layouts_text, &file.extension)
        else {
            messages.push(localization::format(
                "stamina_import.no_caps",
                &FormatArgs::new().insert("path", file.path.display()),
            ));
            continue;
        };
        let extracted = stamina_data::legacy_phrases::extract(&data.raw, &caps);
        skipped += extracted.skipped;
        if data.raw.contains('\0') {
            messages.push(localization::format(
                "stamina_import.nul_data",
                &FormatArgs::new().insert("path", file.path.display()),
            ));
        }
        let lines = extracted.phrases;
        if lines.is_empty() {
            continue;
        }
        let phrase_identity = legacy_hash::digest(&[
            root.to_string_lossy().as_bytes(),
            file.path.to_string_lossy().as_bytes(),
            data.raw.as_bytes(),
            caps.as_bytes(),
        ]);
        let mut phrase_identity = phrase_identity;
        let mut suffix = 2_u64;
        let outcome = loop {
            match catalog.import_legacy_phrases(lang, &phrase_identity, &lines) {
                Ok(LegacyPhraseImport::AlreadyPresent) if copy_conflicts => {
                    phrase_identity = legacy_hash::digest(&[
                        identity_data.as_bytes(),
                        file.path.to_string_lossy().as_bytes(),
                        &suffix.to_le_bytes(),
                    ]);
                    suffix += 1;
                }
                other => break other,
            }
        };
        match outcome {
            Ok(LegacyPhraseImport::Imported(n)) => messages.push(localization::format(
                "stamina_import.phrases_imported",
                &FormatArgs::new().count(n as i64).insert("count", n),
            )),
            Ok(LegacyPhraseImport::AlreadyPresent) => {
                messages.push(localization::tr("stamina_import.phrases_already"))
            }
            Err(e) => messages.push(localization::format(
                "stamina_import.phrases_error",
                &FormatArgs::new()
                    .insert("path", file.path.display())
                    .insert("error", e),
            )),
        }
    }
    if skipped > 0 {
        messages.push(localization::format(
            "stamina_import.skipped",
            &FormatArgs::new()
                .count(skipped as i64)
                .insert("count", skipped),
        ));
    }
    messages.push(localization::tr("stamina_import.phrase_algorithm"));
    Ok(messages.join("\n"))
}

fn resolved_destination(path: &Path) -> Option<std::path::PathBuf> {
    let mut missing = Vec::new();
    let mut parent = path;
    while !parent.exists() {
        missing.push(parent.file_name()?.to_os_string());
        parent = parent.parent()?;
    }
    let mut resolved = parent.canonicalize().ok()?;
    for component in missing.into_iter().rev() {
        resolved.push(component);
    }
    Some(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        sync::atomic::{AtomicU64, Ordering},
    };

    #[test]
    fn identifies_languages_for_regional_and_shared_layouts() {
        use stamina_data::legacy_content::ContentFile;
        let mut file = ContentFile {
            path: "Data/lessons.en".into(),
            extension: "en".into(),
            layouts: vec![],
            content: Content::Lessons(vec![]),
        };
        for (code, expected) in [
            ("00000809", ContentLanguage::English),
            ("a0010419", ContentLanguage::Russian),
            ("0000040a", ContentLanguage::Spanish),
            ("00000401", ContentLanguage::Arabic),
            ("0000040c", ContentLanguage::French),
            ("00000416", ContentLanguage::Portuguese),
            ("00000407", ContentLanguage::German),
            ("00000410", ContentLanguage::Italian),
            ("0000041f", ContentLanguage::Turkish),
            ("00000429", ContentLanguage::Persian),
        ] {
            file.extension = "other".into();
            file.layouts = vec![code.into()];
            assert_eq!(language(&file), Some(expected), "{code}");
        }
        file.extension = "fr".into();
        file.layouts = vec!["0000040c".into(), "00001009".into()];
        assert_eq!(language(&file), Some(ContentLanguage::French));
        file.extension = "ru".into();
        file.layouts = vec!["00000419".into(), "00010440".into()];
        assert_eq!(language(&file), Some(ContentLanguage::Russian));
        file.extension = "other".into();
        file.layouts = vec!["00000409".into(), "0000040c".into()];
        assert_eq!(language(&file), None);
        file.layouts = vec!["00000411".into()];
        assert_eq!(language(&file), None);
    }

    fn fixture() -> std::path::PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "staminator-legacy-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("source/Data")).unwrap();
        fs::create_dir_all(root.join("source/Users/Alice")).unwrap();
        fs::write(
            root.join("source/Layouts.ini"),
            b"[LAYOUTS]\r\n00000409=en,en,English,abc\r\n[en]\r\nCaps=ABCDEFGHIJKLMNOPQRSTUVWXYZ\r\n",
        )
        .unwrap();
        fs::write(root.join("source/Data/lessons.en"), b"[#] First\r\nabc\r\n").unwrap();
        fs::write(
            root.join("source/Users/Alice/progress.en"),
            b"01.01.2024\t120\t1.5\t2:30\r\n",
        )
        .unwrap();
        fs::write(
            root.join("source/Users/Alice/Options.ini"),
            b"[SOUND]\r\nMusic=0\r\n",
        )
        .unwrap();
        root
    }

    #[test]
    fn phrase_only_import_does_not_report_an_unrelated_profile_batch() {
        let root = fixture();
        let source = root.join("source");
        fs::write(
            source.join("Data/phrases.en"),
            b"First complete sentence.\r\n",
        )
        .unwrap();
        let mut users =
            UserStore::load_database(root.join("db.sqlite"), &root.join("missing.json")).unwrap();
        let mut catalog = ContentCatalog::fixture();
        catalog.set_phrase_root(root.join("phrases"));
        let preview = inspect(&source, Encoding::Utf8).unwrap();
        let index = preview
            .content
            .files
            .iter()
            .position(|file| matches!(file.content, Content::Phrases(_)))
            .unwrap();
        let report = commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Utf8,
            Selection {
                files: &[index],
                profiles: &[],
                copy_conflicts: false,
            },
        )
        .unwrap();
        assert!(!report.contains(&localization::tr("stamina_import.already_batch")));
        assert!(root.join("phrases/en").exists());
        drop(users);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn same_named_lessons_in_distinct_groups_are_both_imported() {
        let root = fixture();
        let source = root.join("source");
        fs::write(
            source.join("Data/lessons.en"),
            b"[#]>Group A\r\n[#] One\r\nabc\r\n[#]<\r\n[#]>Group B\r\n[#] One\r\ndef\r\n[#]<\r\n[#] Empty\r\n",
        )
        .unwrap();
        let mut users =
            UserStore::load_database(root.join("db.sqlite"), &root.join("missing.json")).unwrap();
        let mut catalog = ContentCatalog::fixture();
        let preview = inspect(&source, Encoding::Utf8).unwrap();
        let mut db = users.database().unwrap().unwrap();
        db.create_user_lesson(&stamina_data::JsonLesson {
            version: 1,
            id: "existing".into(),
            title: "Group A".into(),
            language: "en".into(),
            description: None,
            text: "example".into(),
        })
        .unwrap();
        db.create_user_lesson(&stamina_data::JsonLesson {
            version: 1,
            id: "empty-name".into(),
            title: "Empty".into(),
            language: "en".into(),
            description: None,
            text: "existing".into(),
        })
        .unwrap();
        drop(db);
        assert!(!lesson_name_conflict(&users, &preview.content.files[0]));
        commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Utf8,
            Selection {
                files: &[0],
                profiles: &[],
                copy_conflicts: false,
            },
        )
        .unwrap();
        assert_eq!(
            users
                .database()
                .unwrap()
                .unwrap()
                .list_lessons()
                .unwrap()
                .len(),
            4
        );
        drop(users);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn import_is_repeatable_and_survives_subsequent_profile_save() {
        let root = fixture();
        let source = root.join("source");
        let before = fs::read(source.join("Data/lessons.en")).unwrap();
        let mut users =
            UserStore::load_database(root.join("db.sqlite"), &root.join("missing.json")).unwrap();
        let mut catalog = ContentCatalog::fixture();
        let preview = inspect(&source, Encoding::Utf8).unwrap();
        let active = users.active_profile_id().to_owned();
        let report = commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Utf8,
            Selection {
                files: &[0],
                profiles: &[0],
                copy_conflicts: false,
            },
        )
        .unwrap();
        assert!(report.contains("уроков: 1"));
        assert_eq!(users.active_profile_id(), active);
        assert_eq!(
            users
                .profiles()
                .iter()
                .find(|p| p.name == "Alice")
                .unwrap()
                .results[0]
                .mode,
            "legacy.stamina"
        );
        users.save().unwrap();
        let again = commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Utf8,
            Selection {
                files: &[0],
                profiles: &[0],
                copy_conflicts: false,
            },
        )
        .unwrap();
        assert!(again.contains("уже импортирована"));
        drop(users);
        let reopened =
            UserStore::load_database(root.join("db.sqlite"), &root.join("missing.json")).unwrap();
        assert_eq!(
            reopened
                .profiles()
                .iter()
                .filter(|p| p.name == "Alice")
                .count(),
            1
        );
        assert!(
            !reopened
                .profiles()
                .iter()
                .find(|p| p.name == "Alice")
                .unwrap()
                .audio_settings
                .music_enabled
        );
        assert_eq!(
            reopened
                .database()
                .unwrap()
                .unwrap()
                .list_lessons()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(fs::read(source.join("Data/lessons.en")).unwrap(), before);
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn changed_source_is_rejected_before_import() {
        let root = fixture();
        let source = root.join("source");
        let mut users =
            UserStore::load_database(root.join("db.sqlite"), &root.join("missing.json")).unwrap();
        let mut catalog = ContentCatalog::fixture();
        let preview = inspect(&source, Encoding::Utf8).unwrap();
        fs::write(source.join("Data/lessons.en"), b"[#] Other\r\nxyz\r\n").unwrap();
        assert!(
            commit(
                &mut users,
                &mut catalog,
                &preview,
                &source,
                Encoding::Utf8,
                Selection {
                    files: &[0],
                    profiles: &[0],
                    copy_conflicts: false
                }
            )
            .is_err()
        );
        assert!(
            users
                .database()
                .unwrap()
                .unwrap()
                .list_lessons()
                .unwrap()
                .is_empty()
        );
        drop(users);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copies_conflicting_profiles_lessons_and_phrase_batches_on_request() {
        let root = fixture();
        let source = root.join("source");
        fs::write(
            source.join("Data/phrases.en"),
            b"First phrase.\r\nSecond phrase.\r\n",
        )
        .unwrap();
        let mut users =
            UserStore::load_database(root.join("db.sqlite"), &root.join("missing.json")).unwrap();
        let mut catalog = ContentCatalog::fixture();
        catalog.set_phrase_root(root.join("phrases"));
        let preview = inspect(&source, Encoding::Utf8).unwrap();
        let files: Vec<_> = (0..preview.content.files.len()).collect();
        let selection = || Selection {
            files: &files,
            profiles: &[0],
            copy_conflicts: true,
        };
        commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Utf8,
            selection(),
        )
        .unwrap();
        commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Utf8,
            selection(),
        )
        .unwrap();
        assert!(users.profiles().iter().any(|p| p.name == "Alice (2)"));
        assert_eq!(
            users
                .database()
                .unwrap()
                .unwrap()
                .list_lessons()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(fs::read_dir(root.join("phrases/en")).unwrap().count(), 2);
        drop(users);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn refuses_destination_inside_the_source_installation() {
        let root = fixture();
        let source = root.join("source");
        let mut users =
            UserStore::load_database(source.join("db.sqlite"), &root.join("missing.json")).unwrap();
        let mut catalog = ContentCatalog::fixture();
        let preview = inspect(&source, Encoding::Utf8).unwrap();
        assert!(
            commit(
                &mut users,
                &mut catalog,
                &preview,
                &source,
                Encoding::Utf8,
                Selection {
                    files: &[0],
                    profiles: &[],
                    copy_conflicts: false
                }
            )
            .is_err()
        );
        assert!(
            users
                .database()
                .unwrap()
                .unwrap()
                .list_lessons()
                .unwrap()
                .is_empty()
        );
        drop(users);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn destination_check_resolves_missing_files_against_existing_parent() {
        let root = fixture();
        let source = root.join("source");
        let catalog = ContentCatalog::fixture();
        let outside = UserStore::load_from(root.join("new/outside.json")).unwrap();
        assert!(check_destination(&outside, &catalog, &source).is_ok());
        let inside = UserStore::load_from(source.join("new/inside.json")).unwrap();
        assert!(check_destination(&inside, &catalog, &source).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn conflict_skip_then_copy_preserves_existing_profile_and_imports_settings() {
        let root = fixture();
        let source = root.join("source");
        let mut users =
            UserStore::load_database(root.join("db.sqlite"), &root.join("missing.json")).unwrap();
        users.create("Alice").unwrap();
        let existing = users.active_profile_id().to_owned();
        let mut catalog = ContentCatalog::fixture();
        let preview = inspect(&source, Encoding::Utf8).unwrap();
        let selection = |copy_conflicts| Selection {
            files: &[0],
            profiles: &[0],
            copy_conflicts,
        };
        commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Utf8,
            selection(false),
        )
        .unwrap();
        assert_eq!(
            users
                .profiles()
                .iter()
                .filter(|p| p.name == "Alice")
                .count(),
            1
        );
        commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Utf8,
            selection(true),
        )
        .unwrap();
        assert_eq!(users.active_profile_id(), existing);
        let copy = users
            .profiles()
            .iter()
            .find(|p| p.name == "Alice (2)")
            .unwrap();
        assert_eq!(copy.results.len(), 1);
        assert!(!copy.audio_settings.music_enabled);
        drop(users);
        let reopened =
            UserStore::load_database(root.join("db.sqlite"), &root.join("missing.json")).unwrap();
        assert!(
            !reopened
                .profiles()
                .iter()
                .find(|p| p.name == "Alice (2)")
                .unwrap()
                .audio_settings
                .music_enabled
        );
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_selection_and_stale_snapshot_do_not_modify_database() {
        let root = fixture();
        let source = root.join("source");
        let path = root.join("db.sqlite");
        let mut first = UserStore::load_database(path.clone(), &root.join("missing.json")).unwrap();
        let mut second =
            UserStore::load_database(path.clone(), &root.join("missing.json")).unwrap();
        let mut catalog = ContentCatalog::fixture();
        let preview = inspect(&source, Encoding::Utf8).unwrap();
        let selection = |files| Selection {
            files,
            profiles: &[0],
            copy_conflicts: false,
        };
        assert!(
            commit(
                &mut first,
                &mut catalog,
                &preview,
                &source,
                Encoding::Utf8,
                selection(&[99])
            )
            .is_err()
        );
        second.create("Other").unwrap();
        assert!(
            commit(
                &mut first,
                &mut catalog,
                &preview,
                &source,
                Encoding::Utf8,
                selection(&[0])
            )
            .is_err()
        );
        let database = second.database().unwrap().unwrap();
        assert!(database.list_lessons().unwrap().is_empty());
        assert!(
            !database
                .load_snapshot()
                .unwrap()
                .profiles
                .iter()
                .any(|p| p.name == "Alice")
        );
        drop(database);
        drop(first);
        drop(second);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn changed_lesson_file_does_not_duplicate_unchanged_lessons() {
        let root = fixture();
        let source = root.join("source");
        let lessons = source.join("Data/lessons.en");
        fs::write(&lessons, b"[#] First\r\nabc\r\n[#] Second\r\ndef\r\n").unwrap();
        let mut users =
            UserStore::load_database(root.join("db.sqlite"), &root.join("missing.json")).unwrap();
        let mut catalog = ContentCatalog::fixture();
        let selection = || Selection {
            files: &[0],
            profiles: &[],
            copy_conflicts: false,
        };
        let preview = inspect(&source, Encoding::Utf8).unwrap();
        commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Utf8,
            selection(),
        )
        .unwrap();
        fs::write(
            &lessons,
            b"[#] New\r\nnew\r\n[#] First\r\nabc\r\n[#] Second revised\r\nchanged\r\n",
        )
        .unwrap();
        let preview = inspect(&source, Encoding::Utf8).unwrap();
        commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Utf8,
            selection(),
        )
        .unwrap();
        let all = users.database().unwrap().unwrap().list_lessons().unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(all.iter().filter(|(l, _)| l.title == "First").count(), 1);
        drop(users);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn previously_skipped_profile_can_be_imported_after_name_conflict_is_resolved() {
        let root = fixture();
        let source = root.join("source");
        let mut users =
            UserStore::load_database(root.join("db.sqlite"), &root.join("missing.json")).unwrap();
        let conflicting_id = users.create("Alice").unwrap().id.clone();
        let mut catalog = ContentCatalog::fixture();
        let preview = inspect(&source, Encoding::Utf8).unwrap();
        let selection = || Selection {
            files: &[0],
            profiles: &[0],
            copy_conflicts: false,
        };
        commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Utf8,
            selection(),
        )
        .unwrap();
        users.rename(&conflicting_id, "Existing").unwrap();
        commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Utf8,
            selection(),
        )
        .unwrap();
        assert!(
            users
                .profiles()
                .iter()
                .any(|profile| profile.name == "Alice" && profile.results.len() == 1)
        );
        assert_eq!(
            users
                .database()
                .unwrap()
                .unwrap()
                .list_lessons()
                .unwrap()
                .len(),
            1
        );
        drop(users);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_caps_reports_skipped_phrase_file_without_writing_it() {
        let root = fixture();
        let source = root.join("source");
        fs::write(
            source.join("Layouts.ini"),
            b"[LAYOUTS]\r\n00000409=en,en,English,abc\r\n",
        )
        .unwrap();
        fs::write(
            source.join("Data/phrases.en"),
            b"First complete phrase.\r\n",
        )
        .unwrap();
        let mut users =
            UserStore::load_database(root.join("db.sqlite"), &root.join("missing.json")).unwrap();
        let mut catalog = ContentCatalog::fixture();
        catalog.set_phrase_root(root.join("phrases"));
        let preview = inspect(&source, Encoding::Utf8).unwrap();
        let index = preview
            .content
            .files
            .iter()
            .position(|f| matches!(f.content, Content::Phrases(_)))
            .unwrap();
        let report = commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Utf8,
            Selection {
                files: &[index],
                profiles: &[],
                copy_conflicts: false,
            },
        )
        .unwrap();
        assert!(report.contains("Caps"));
        assert!(!root.join("phrases/en").exists());
        drop(users);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn imports_lessons_for_regional_and_additional_languages() {
        let root = fixture();
        let source = root.join("source");
        fs::write(
            source.join("Layouts.ini"),
            b"[LAYOUTS]\r\n00000809=en,uk,English,abc\r\n0000040c=fr,fr,French,abc\r\n",
        )
        .unwrap();
        fs::write(source.join("Data/lessons.uk"), b"[#] English\r\nabc\r\n").unwrap();
        fs::write(source.join("Data/lessons.fr"), b"[#] French\r\ndef\r\n").unwrap();
        let mut users =
            UserStore::load_database(root.join("db.sqlite"), &root.join("missing.json")).unwrap();
        let mut catalog = ContentCatalog::fixture();
        let preview = inspect(&source, Encoding::Utf8).unwrap();
        let files: Vec<_> = (0..preview.content.files.len()).collect();
        commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Utf8,
            Selection {
                files: &files,
                profiles: &[],
                copy_conflicts: false,
            },
        )
        .unwrap();
        let lessons = users.database().unwrap().unwrap().list_lessons().unwrap();
        assert!(
            lessons
                .iter()
                .any(|(l, _)| l.title == "English" && l.language == "en")
        );
        assert!(
            lessons
                .iter()
                .any(|(l, _)| l.title == "French" && l.language == "fr")
        );
        drop(users);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn imports_valid_history_and_reports_invalid_dates_and_durations() {
        let root = fixture();
        let source = root.join("source");
        fs::write(source.join("Users/Alice/progress.en"),
            b"29.02.2024\t150\t1.25\t2:15\r\n31.02.2024\t100\t2\t1:10\r\n01.01.2024\t90\t3\t3:60\r\n01.01.1960\t100\t1\t1:10\r\n").unwrap();
        let mut users =
            UserStore::load_database(root.join("db.sqlite"), &root.join("missing.json")).unwrap();
        let mut catalog = ContentCatalog::fixture();
        let preview = inspect(&source, Encoding::Utf8).unwrap();
        let report = commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Utf8,
            Selection {
                files: &[],
                profiles: &[0],
                copy_conflicts: false,
            },
        )
        .unwrap();
        let records = &users
            .profiles()
            .iter()
            .find(|profile| profile.name == "Alice")
            .unwrap()
            .results;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].cpm, 150.0);
        assert_eq!(records[0].error_percent, 1.25);
        assert_eq!(records[0].elapsed_ms, 135_000);
        assert!(report.contains('3'), "{report}");
        drop(users);
        let reopened =
            UserStore::load_database(root.join("db.sqlite"), &root.join("missing.json")).unwrap();
        assert_eq!(
            reopened
                .profiles()
                .iter()
                .find(|profile| profile.name == "Alice")
                .unwrap()
                .results
                .len(),
            1
        );
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unsupported_language_and_missing_caps_do_not_write_phrase_batches() {
        let root = fixture();
        let source = root.join("source");
        fs::write(source.join("Layouts.ini"), b"[LAYOUTS]\r\n00000409=en,en,English,abc\r\n0000040c=fr,fr,French,abc\r\n00000411=jp,jp,Japanese,abc\r\n").unwrap();
        fs::write(
            source.join("Data/phrases.en"),
            b"First complete phrase.\r\n",
        )
        .unwrap();
        fs::write(
            source.join("Data/phrases.fr"),
            b"Premiere phrase complete.\r\n",
        )
        .unwrap();
        fs::write(
            source.join("Data/lessons.jp"),
            b"[#] Unsupported\r\nabc\r\n",
        )
        .unwrap();
        let mut users =
            UserStore::load_database(root.join("db.sqlite"), &root.join("missing.json")).unwrap();
        let mut catalog = ContentCatalog::fixture();
        catalog.set_phrase_root(root.join("phrases"));
        let preview = inspect(&source, Encoding::Utf8).unwrap();
        let selected: Vec<_> = preview
            .content
            .files
            .iter()
            .enumerate()
            .filter_map(|(i, file)| {
                (file.extension == "fr"
                    || file.extension == "jp"
                    || matches!(file.content, Content::Phrases(_)))
                .then_some(i)
            })
            .collect();
        let report = commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Utf8,
            Selection {
                files: &selected,
                profiles: &[],
                copy_conflicts: false,
            },
        )
        .unwrap();
        assert!(report.contains("Caps"), "{report}");
        assert!(report.contains("phrases.fr"), "{report}");
        assert!(report.contains("lessons.jp"), "{report}");
        assert!(!root.join("phrases").exists());
        assert!(
            users
                .database()
                .unwrap()
                .unwrap()
                .list_lessons()
                .unwrap()
                .is_empty()
        );
        drop(users);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn duplicate_selection_is_rejected_before_any_data_is_written() {
        let root = fixture();
        let source = root.join("source");
        let mut users =
            UserStore::load_database(root.join("db.sqlite"), &root.join("missing.json")).unwrap();
        let mut catalog = ContentCatalog::fixture();
        let preview = inspect(&source, Encoding::Utf8).unwrap();
        for (files, profiles) in [(&[0, 0][..], &[0][..]), (&[0][..], &[0, 0][..])] {
            assert!(
                commit(
                    &mut users,
                    &mut catalog,
                    &preview,
                    &source,
                    Encoding::Utf8,
                    Selection {
                        files,
                        profiles,
                        copy_conflicts: false
                    }
                )
                .is_err()
            );
            assert_eq!(users.profiles().len(), 1);
            assert!(
                users
                    .database()
                    .unwrap()
                    .unwrap()
                    .list_lessons()
                    .unwrap()
                    .is_empty()
            );
        }
        drop(users);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn phrase_write_failure_is_reported_without_losing_committed_lesson() {
        let root = fixture();
        let source = root.join("source");
        fs::write(
            source.join("Data/phrases.en"),
            b"First complete phrase.\r\n",
        )
        .unwrap();
        fs::write(root.join("not-a-directory"), b"occupied").unwrap();
        let mut users =
            UserStore::load_database(root.join("db.sqlite"), &root.join("missing.json")).unwrap();
        let mut catalog = ContentCatalog::fixture();
        catalog.set_phrase_root(root.join("not-a-directory"));
        let preview = inspect(&source, Encoding::Utf8).unwrap();
        let files: Vec<_> = (0..preview.content.files.len()).collect();
        let report = commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Utf8,
            Selection {
                files: &files,
                profiles: &[],
                copy_conflicts: false,
            },
        )
        .unwrap();
        assert!(report.contains("phrases.en"), "{report}");
        assert_eq!(
            users
                .database()
                .unwrap()
                .unwrap()
                .list_lessons()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(fs::read(root.join("not-a-directory")).unwrap(), b"occupied");
        fs::remove_file(root.join("not-a-directory")).unwrap();
        fs::create_dir(root.join("not-a-directory")).unwrap();
        commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Utf8,
            Selection {
                files: &files,
                profiles: &[],
                copy_conflicts: false,
            },
        )
        .unwrap();
        assert_eq!(
            fs::read_dir(root.join("not-a-directory/en"))
                .unwrap()
                .count(),
            1
        );
        assert_eq!(
            users
                .database()
                .unwrap()
                .unwrap()
                .list_lessons()
                .unwrap()
                .len(),
            1
        );
        drop(users);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn imports_windows1251_ru_and_en_without_changing_source_files() {
        let root = fixture();
        let source = root.join("source");
        fs::write(source.join("Layouts.ini"), b"[LAYOUTS]\r\n00000409=en,en,English,abc\r\n00000419=ru,ru,Russian,abc\r\n[en]\r\nCaps=ABCDEFGHIJKLMNOPQRSTUVWXYZ\r\n[ru]\r\nCaps=\xc0\xc1\xc2\xc3\xc4\xc5\xa8\xc6\xc7\xc8\xc9\xca\xcb\xcc\xcd\xce\xcf\xd0\xd1\xd2\xd3\xd4\xd5\xd6\xd7\xd8\xd9\xda\xdb\xdc\xdd\xde\xdf\r\n").unwrap();
        fs::write(
            source.join("Data/lessons.ru"),
            b"[#] \xd0\xf3\xf1\xf1\xea\xe8\xe9 \xf3\xf0\xee\xea\r\n\xef\xf0\xe8\xe2\xe5\xf2\r\n",
        )
        .unwrap();
        fs::write(source.join("Data/phrases.ru"), b"\xcf\xf0\xe8\xe2\xe5\xf2, \xfd\xf2\xee \xf5\xee\xf0\xee\xf8\xe0\xff \xf4\xf0\xe0\xe7\xe0.\r\n").unwrap();
        fs::write(
            source.join("Data/phrases.en"),
            b"This is an English phrase.\r\n",
        )
        .unwrap();
        fs::write(
            source.join("Users/Alice/progress.ru"),
            b"02.01.2024\t140\t2.5\t3:15\r\n",
        )
        .unwrap();
        let paths = [
            "Layouts.ini",
            "Data/lessons.ru",
            "Data/lessons.en",
            "Data/phrases.ru",
            "Data/phrases.en",
            "Users/Alice/progress.ru",
            "Users/Alice/progress.en",
            "Users/Alice/Options.ini",
        ];
        let hashes: Vec<_> = paths
            .iter()
            .map(|path| legacy_hash::digest(&[&fs::read(source.join(path)).unwrap()]))
            .collect();
        let mut users =
            UserStore::load_database(root.join("db.sqlite"), &root.join("missing.json")).unwrap();
        let mut catalog = ContentCatalog::fixture();
        catalog.set_phrase_root(root.join("phrases"));
        let preview = inspect(&source, Encoding::Windows1251).unwrap();
        let files: Vec<_> = (0..preview.content.files.len()).collect();
        commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Windows1251,
            Selection {
                files: &files,
                profiles: &[0],
                copy_conflicts: false,
            },
        )
        .unwrap();
        let lessons = users.database().unwrap().unwrap().list_lessons().unwrap();
        assert!(lessons.iter().any(|(lesson, _)| lesson.language == "ru"
            && lesson.title == "Русский урок"
            && lesson.text == "привет"));
        assert!(
            lessons
                .iter()
                .any(|(lesson, _)| lesson.language == "en" && lesson.title == "First")
        );
        let profile = users
            .profiles()
            .iter()
            .find(|profile| profile.name == "Alice")
            .unwrap();
        assert_eq!(profile.results.len(), 2);
        assert!(
            profile
                .results
                .iter()
                .any(|r| r.layout.contains("00000419") && r.cpm == 140.0)
        );
        assert!(
            profile
                .results
                .iter()
                .any(|r| r.layout.contains("00000409") && r.cpm == 120.0)
        );
        assert!(
            catalog
                .phrases(ContentLanguage::Russian)
                .iter()
                .any(|p| p.name == "Привет, это хорошая фраза.")
        );
        assert!(
            catalog
                .phrases(ContentLanguage::English)
                .iter()
                .any(|p| p.name == "This is an English phrase.")
        );
        let after: Vec<_> = paths
            .iter()
            .map(|path| legacy_hash::digest(&[&fs::read(source.join(path)).unwrap()]))
            .collect();
        assert_eq!(hashes, after);
        drop(users);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn existing_lesson_name_conflict_can_be_skipped_or_copied() {
        let root = fixture();
        let source = root.join("source");
        let mut users =
            UserStore::load_database(root.join("db.sqlite"), &root.join("missing.json")).unwrap();
        let mut db = users.database().unwrap().unwrap();
        db.create_user_lesson(&stamina_data::JsonLesson {
            version: 1,
            id: "existing".into(),
            title: "FIRST".into(),
            language: "en".into(),
            description: None,
            text: "Keep this text".into(),
        })
        .unwrap();
        drop(db);
        let mut catalog = ContentCatalog::fixture();
        let preview = inspect(&source, Encoding::Utf8).unwrap();
        let selection = |copy_conflicts| Selection {
            files: &[0],
            profiles: &[],
            copy_conflicts,
        };
        let report = commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Utf8,
            selection(false),
        )
        .unwrap();
        assert!(!report.contains(&localization::tr("stamina_import.already_batch")));
        let lessons = users.database().unwrap().unwrap().list_lessons().unwrap();
        assert_eq!(lessons.len(), 1);
        assert_eq!(lessons[0].0.text, "Keep this text");
        commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Utf8,
            selection(true),
        )
        .unwrap();
        let lessons = users.database().unwrap().unwrap().list_lessons().unwrap();
        assert_eq!(lessons.len(), 2);
        assert!(
            lessons
                .iter()
                .any(|(lesson, _)| lesson.id == "existing" && lesson.text == "Keep this text")
        );
        assert!(
            lessons
                .iter()
                .any(|(lesson, _)| lesson.id != "existing" && lesson.text == "abc")
        );
        drop(users);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_oversized_history_without_committing_lessons_or_profile() {
        let root = fixture();
        let source = root.join("source");
        fs::write(
            source.join("Users/Alice/progress.en"),
            "01.01.2024\t120\t1.5\t2:30\r\n".repeat(10_001),
        )
        .unwrap();
        let mut users =
            UserStore::load_database(root.join("db.sqlite"), &root.join("missing.json")).unwrap();
        let mut catalog = ContentCatalog::fixture();
        let preview = inspect(&source, Encoding::Utf8).unwrap();
        assert!(
            commit(
                &mut users,
                &mut catalog,
                &preview,
                &source,
                Encoding::Utf8,
                Selection {
                    files: &[0],
                    profiles: &[0],
                    copy_conflicts: false
                }
            )
            .is_err()
        );
        assert_eq!(users.profiles().len(), 1);
        assert!(
            users
                .database()
                .unwrap()
                .unwrap()
                .list_lessons()
                .unwrap()
                .is_empty()
        );
        drop(users);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn damaged_options_are_reported_and_valid_history_remains_importable() {
        let root = fixture();
        let source = root.join("source");
        let path = source.join("Users/Alice/Options.ini");
        let damaged = b"[SOUND\r\nMusic=0\r\n";
        fs::write(&path, damaged).unwrap();
        let mut users =
            UserStore::load_database(root.join("db.sqlite"), &root.join("missing.json")).unwrap();
        let mut catalog = ContentCatalog::fixture();
        let preview = inspect(&source, Encoding::Utf8).unwrap();
        assert!(
            preview.profiles[0]
                .issues
                .iter()
                .any(|issue| matches!(issue.kind, legacy_profiles::IssueKind::InvalidOptions))
        );
        commit(
            &mut users,
            &mut catalog,
            &preview,
            &source,
            Encoding::Utf8,
            Selection {
                files: &[],
                profiles: &[0],
                copy_conflicts: false,
            },
        )
        .unwrap();
        let profile = users
            .profiles()
            .iter()
            .find(|profile| profile.name == "Alice")
            .unwrap();
        assert_eq!(profile.results.len(), 1);
        assert!(profile.audio_settings.music_enabled);
        assert_eq!(fs::read(path).unwrap(), damaged);
        drop(users);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn explicitly_selected_encoding_rejects_invalid_file_without_replacement() {
        let root = fixture();
        let source = root.join("source");
        fs::write(
            source.join("Layouts.ini"),
            b"[LAYOUTS]\r\n00000419=ru,ru,Russian,abc\r\n",
        )
        .unwrap();
        let lesson =
            b"[#] \xd0\xf3\xf1\xf1\xea\xe8\xe9 \xf3\xf0\xee\xea\r\n\xef\xf0\xe8\xe2\xe5\xf2\r\n";
        fs::write(source.join("Data/lessons.ru"), lesson).unwrap();
        let bad = inspect(&source, Encoding::Utf8).unwrap();
        assert!(!bad.content.files.iter().any(|file| file.extension == "ru"));
        assert!(
            bad.content
                .issues
                .iter()
                .any(|issue| matches!(issue.kind, legacy_content::IssueKind::InvalidEncoding))
        );
        let good = inspect(&source, Encoding::Windows1251).unwrap();
        let file = good
            .content
            .files
            .iter()
            .find(|file| file.extension == "ru")
            .unwrap();
        assert!(
            matches!(&file.content, Content::Lessons(lessons) if lessons[0].name == "Русский урок")
        );
        assert_eq!(fs::read(source.join("Data/lessons.ru")).unwrap(), lesson);
        fs::remove_dir_all(root).unwrap();
    }
}
