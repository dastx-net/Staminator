//! Read-only lesson and phrase catalog backed by the original Stamina data files.

use crate::localization;
use staminator_core::FormatArgs;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ContentLanguage {
    Russian,
    English,
    Spanish,
    Arabic,
    French,
    Portuguese,
    German,
    Italian,
    Turkish,
    Persian,
}

impl ContentLanguage {
    pub const ALL: [Self; 10] = [
        Self::Russian,
        Self::English,
        Self::Spanish,
        Self::Arabic,
        Self::French,
        Self::Portuguese,
        Self::German,
        Self::Italian,
        Self::Turkish,
        Self::Persian,
    ];
    pub fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap()
    }
    pub fn code(self) -> &'static str {
        [
            "RU", "EN", "ES", "AR", "FR", "PT-BR", "DE", "IT", "TR", "FA",
        ][self.index()]
    }
    pub fn tag(self) -> &'static str {
        [
            "ru", "en", "es", "ar", "fr", "pt-BR", "de", "it", "tr", "fa",
        ][self.index()]
    }
    pub fn name(self) -> &'static str {
        [
            "Русский",
            "English",
            "Español",
            "العربية",
            "Français",
            "Português (Brasil)",
            "Deutsch",
            "Italiano",
            "Türkçe",
            "فارسی",
        ][self.index()]
    }
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim().replace('_', "-");
        Self::ALL.into_iter().find(|v| {
            value.eq_ignore_ascii_case(v.tag())
                || value.eq_ignore_ascii_case(v.code())
                || (*v == Self::Portuguese && value.eq_ignore_ascii_case("pt"))
                || (value
                    .split('-')
                    .next()
                    .is_some_and(|base| base.eq_ignore_ascii_case(v.tag())))
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exercise {
    pub name: String,
    pub text: String,
}

/// Result of publishing one independently atomic legacy phrase file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegacyPhraseImport {
    Imported(usize),
    AlreadyPresent,
}

#[derive(Clone, Debug)]
pub struct ContentCatalog {
    lesson_documents: Vec<(stamina_data::storage::LessonDocument, bool)>,
    russian_lessons: Vec<Exercise>,
    russian_lesson_ids: Vec<String>,
    english_lesson_ids: Vec<String>,
    other_lessons: std::collections::HashMap<ContentLanguage, Vec<Exercise>>,
    other_lesson_ids: std::collections::HashMap<ContentLanguage, Vec<String>>,
    lesson_groups: std::collections::HashMap<String, String>,
    lesson_roots: Vec<PathBuf>,
    data_dir: Option<PathBuf>,
    lesson_diagnostics: String,
    user_phrase_root: Option<PathBuf>,
    loaded_phrase_batches: std::collections::HashSet<PathBuf>,
    direct_phrase_counts: [usize; 2],
    english_lessons: Vec<Exercise>,
    russian_phrases: Vec<Exercise>,
    english_phrases: Vec<Exercise>,
    russian_keys: String,
    english_keys: String,
    russian_caps: String,
    english_caps: String,
    diagnostics: String,
}

impl ContentCatalog {
    /// Load catalog data from `src/stamina_setup/Data` and report missing files.
    pub fn load() -> Self {
        let data_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../src/stamina_setup/Data");
        let executable_lessons = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|p| p.join("lessons")));
        let development_lessons = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../lessons");
        let builtin = executable_lessons
            .filter(|p| p.is_dir())
            .unwrap_or(development_lessons);
        let user_root = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("XDG_DATA_HOME").map(PathBuf::from))
            .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/share")))
            .map(|p| p.join("Staminator/lessons"));
        let phrase_root = user_data_dir().map(|p| p.join("Staminator/phrases"));
        let mut catalog = Self::load_with_roots(&data_dir, builtin, user_root);
        catalog.user_phrase_root = phrase_root;
        catalog.refresh_user_phrases();
        catalog
    }

    fn load_with_roots(
        data_dir: &std::path::Path,
        builtin: PathBuf,
        user_root: Option<PathBuf>,
    ) -> Self {
        let mut catalog = Self::load_from(data_dir);
        catalog.lesson_roots = vec![builtin];
        catalog.user_phrase_root = user_root.as_ref().map(|p| p.join("phrases"));
        if let Some(root) = user_root.clone() {
            catalog.lesson_roots.push(root);
        }
        catalog.refresh_lessons();
        catalog
    }

    fn load_from(data_dir: &std::path::Path) -> Self {
        let mut diagnostics = Vec::new();

        let russian_lessons: Vec<Exercise> = Vec::new();
        let english_lessons: Vec<Exercise> = Vec::new();
        let russian_phrases = load_phrases(
            &data_dir.join("phrases.ru"),
            "Russian phrases",
            &mut diagnostics,
        );
        let english_phrases = load_phrases(
            &data_dir.join("phrases.en"),
            "English phrases",
            &mut diagnostics,
        );
        let layouts_path = data_dir.join("../Layouts.ini");
        let layouts = stamina_data::read_layouts(&layouts_path).unwrap_or_default();
        let caps = read_caps(&layouts_path);
        let russian_keys = layouts
            .iter()
            .find(|layout| layout.code == "00000419")
            .map(|layout| layout.keys.clone())
            .unwrap_or_else(|| "ёйцукенгшщзхъфывапролджэячсмитьбю1234567890".into());
        let english_keys = layouts
            .iter()
            .find(|layout| layout.code == "00000409")
            .map(|layout| layout.keys.clone())
            .unwrap_or_else(|| "qwertyuiopasdfghjklzxcvbnm1234567890".into());
        let russian_caps = caps.get("ru").cloned().unwrap_or_default();
        let english_caps = caps.get("en").cloned().unwrap_or_default();

        Self {
            lesson_documents: Vec::new(),
            russian_lesson_ids: (0..russian_lessons.len())
                .map(|i| format!("legacy.ru.{i}"))
                .collect(),
            english_lesson_ids: (0..english_lessons.len())
                .map(|i| format!("legacy.en.{i}"))
                .collect(),
            lesson_groups: std::collections::HashMap::new(),
            other_lessons: Default::default(),
            other_lesson_ids: Default::default(),
            lesson_roots: Vec::new(),
            data_dir: Some(data_dir.to_owned()),
            lesson_diagnostics: String::new(),
            user_phrase_root: None,
            loaded_phrase_batches: Default::default(),
            direct_phrase_counts: [russian_phrases.len(), english_phrases.len()],
            russian_lessons,
            english_lessons,
            russian_phrases,
            english_phrases,
            russian_keys,
            english_keys,
            russian_caps,
            english_caps,
            diagnostics: diagnostics.join("\n"),
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture() -> Self {
        Self {
            lesson_documents: Vec::new(),
            russian_lesson_ids: vec!["ru.1".into(), "ru.2".into()],
            english_lesson_ids: vec!["en.1".into(), "en.2".into()],
            lesson_groups: std::collections::HashMap::new(),
            other_lessons: Default::default(),
            other_lesson_ids: Default::default(),
            lesson_roots: Vec::new(),
            data_dir: None,
            lesson_diagnostics: String::new(),
            user_phrase_root: None,
            loaded_phrase_batches: Default::default(),
            direct_phrase_counts: [0; 2],
            russian_lessons: vec![
                Exercise {
                    name: "RU home row".into(),
                    text: "фыва олдж".into(),
                },
                Exercise {
                    name: "RU words".into(),
                    text: "мир дом".into(),
                },
            ],
            english_lessons: vec![
                Exercise {
                    name: "EN home row".into(),
                    text: "asdf jkl;".into(),
                },
                Exercise {
                    name: "EN words".into(),
                    text: "calm desk".into(),
                },
            ],
            russian_phrases: vec![
                Exercise {
                    name: "Кот спит.".into(),
                    text: "Кот спит. ".into(),
                },
                Exercise {
                    name: "Дом у реки.".into(),
                    text: "Дом у реки. ".into(),
                },
            ],
            english_phrases: vec![
                Exercise {
                    name: "Cats nap.".into(),
                    text: "Cats nap. ".into(),
                },
                Exercise {
                    name: "Birds fly.".into(),
                    text: "Birds fly. ".into(),
                },
            ],
            russian_keys: "фывапролдж".into(),
            english_keys: "asdfjkl;".into(),
            russian_caps: "ФЫВАПРОЛДЖ".into(),
            english_caps: "ASDFJKL".into(),
            diagnostics: String::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture_empty() -> Self {
        Self {
            lesson_documents: Vec::new(),
            russian_lesson_ids: Vec::new(),
            english_lesson_ids: Vec::new(),
            lesson_groups: std::collections::HashMap::new(),
            other_lessons: Default::default(),
            other_lesson_ids: Default::default(),
            lesson_roots: Vec::new(),
            data_dir: None,
            lesson_diagnostics: String::new(),
            user_phrase_root: None,
            loaded_phrase_batches: Default::default(),
            direct_phrase_counts: [0; 2],
            russian_lessons: Vec::new(),
            english_lessons: Vec::new(),
            russian_phrases: Vec::new(),
            english_phrases: Vec::new(),
            russian_keys: String::new(),
            english_keys: String::new(),
            russian_caps: String::new(),
            english_caps: String::new(),
            diagnostics: localization::tr("content.no_training_content"),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_lesson_roots(&mut self, roots: Vec<PathBuf>) {
        self.lesson_roots = roots;
        self.refresh_lessons();
    }

    #[cfg(test)]
    pub(crate) fn set_phrase_root(&mut self, root: PathBuf) {
        self.user_phrase_root = Some(root);
        self.refresh_user_phrases();
    }

    pub fn refresh_lessons(&mut self) {
        let catalog = stamina_data::load_lesson_catalog(&self.lesson_roots);
        self.lesson_documents.clear();
        self.russian_lessons.clear();
        self.english_lessons.clear();
        self.russian_lesson_ids.clear();
        self.english_lesson_ids.clear();
        self.other_lessons.clear();
        self.other_lesson_ids.clear();
        self.lesson_groups.clear();
        for entry in catalog.lessons {
            let group = self
                .lesson_roots
                .iter()
                .find_map(|root| entry.path.strip_prefix(root).ok())
                .and_then(|path| path.parent())
                .filter(|path| !path.as_os_str().is_empty())
                .map(|path| path.display().to_string());
            let lesson = entry.lesson;
            if let Some(group) = group.as_ref() {
                self.lesson_groups.insert(lesson.id.clone(), group.clone());
            }
            let document = stamina_data::storage::LessonDocument {
                version: lesson.version,
                id: lesson.id.clone(),
                title: lesson.title.clone(),
                language: lesson.language.clone(),
                description: lesson.description.clone(),
                text: lesson.text.clone(),
            };
            let built_in = self
                .lesson_roots
                .first()
                .is_some_and(|root| entry.path.starts_with(root))
                && !self
                    .lesson_roots
                    .iter()
                    .skip(1)
                    .any(|root| entry.path.starts_with(root));
            self.lesson_documents.push((document, built_in));
            let Some(language) = ContentLanguage::parse(&lesson.language) else {
                continue;
            };
            let (items, ids) = match language {
                ContentLanguage::Russian => {
                    (&mut self.russian_lessons, &mut self.russian_lesson_ids)
                }
                ContentLanguage::English => {
                    (&mut self.english_lessons, &mut self.english_lesson_ids)
                }
                _ => (
                    self.other_lessons.entry(language).or_default(),
                    self.other_lesson_ids.entry(language).or_default(),
                ),
            };
            ids.push(lesson.id);
            items.push(Exercise {
                name: group.map_or_else(
                    || lesson.title.clone(),
                    |group| format!("{group} / {}", lesson.title),
                ),
                text: lesson.text,
            });
        }
        self.lesson_diagnostics = catalog
            .diagnostics
            .iter()
            .map(localization::lesson_diagnostic)
            .collect::<Vec<_>>()
            .join("\n");
    }

    /// Re-render startup file diagnostics using the currently selected UI language.
    /// This reads diagnostic sources again but leaves lessons, phrases, and progress intact.
    pub fn refresh_diagnostics(&mut self) {
        if self.data_dir.is_none() && !self.diagnostics.is_empty() {
            self.diagnostics = localization::tr("content.no_training_content");
        }
        if let Some(data_dir) = self.data_dir.as_ref() {
            let mut diagnostics = Vec::new();
            let _ = load_phrases(
                &data_dir.join("phrases.ru"),
                "Russian phrases",
                &mut diagnostics,
            );
            let _ = load_phrases(
                &data_dir.join("phrases.en"),
                "English phrases",
                &mut diagnostics,
            );
            self.diagnostics = diagnostics.join("\n");
        }
        let catalog = stamina_data::load_lesson_catalog(&self.lesson_roots);
        self.lesson_diagnostics = catalog
            .diagnostics
            .iter()
            .map(localization::lesson_diagnostic)
            .collect::<Vec<_>>()
            .join("\n");
    }

    /// Replace the displayed lesson catalog with documents loaded from persistent storage.
    /// The boolean marks built-in documents, which the editor must not overwrite.
    pub fn set_stored_lessons(
        &mut self,
        lessons: Vec<(stamina_data::storage::LessonDocument, bool)>,
    ) {
        self.lesson_documents = lessons;
        self.russian_lessons.clear();
        self.english_lessons.clear();
        self.russian_lesson_ids.clear();
        self.english_lesson_ids.clear();
        self.other_lessons.clear();
        self.other_lesson_ids.clear();
        for (lesson, _) in &self.lesson_documents {
            let Some(language) = ContentLanguage::parse(&lesson.language) else {
                continue;
            };
            let (items, ids) = match language {
                ContentLanguage::Russian => {
                    (&mut self.russian_lessons, &mut self.russian_lesson_ids)
                }
                ContentLanguage::English => {
                    (&mut self.english_lessons, &mut self.english_lesson_ids)
                }
                _ => (
                    self.other_lessons.entry(language).or_default(),
                    self.other_lesson_ids.entry(language).or_default(),
                ),
            };
            ids.push(lesson.id.clone());
            let name = self.lesson_groups.get(&lesson.id).map_or_else(
                || lesson.title.clone(),
                |group| format!("{group} / {}", lesson.title),
            );
            items.push(Exercise {
                name,
                text: lesson.text.clone(),
            });
        }
    }

    pub fn stored_lessons(&self) -> &[(stamina_data::storage::LessonDocument, bool)] {
        &self.lesson_documents
    }

    /// Return lesson group paths keyed by lesson ID.
    pub fn lesson_groups(&self) -> &std::collections::HashMap<String, String> {
        &self.lesson_groups
    }

    /// Replace the known lesson group paths keyed by lesson ID.
    pub fn set_lesson_groups(&mut self, groups: std::collections::HashMap<String, String>) {
        self.lesson_groups = groups;
    }

    /// Look up the complete stored document and whether it is built in.
    pub fn lesson_document(
        &self,
        id: &str,
    ) -> Option<(&stamina_data::storage::LessonDocument, bool)> {
        self.lesson_documents
            .iter()
            .find(|(lesson, _)| lesson.id == id)
            .map(|(lesson, built_in)| (lesson, *built_in))
    }

    pub fn lesson_id(&self, language: ContentLanguage, index: usize) -> Option<&str> {
        let ids = match language {
            ContentLanguage::Russian => &self.russian_lesson_ids,
            ContentLanguage::English => &self.english_lesson_ids,
            _ => {
                return self
                    .other_lesson_ids
                    .get(&language)
                    .and_then(|ids| ids.get(index))
                    .map(String::as_str);
            }
        };
        ids.get(index).map(String::as_str)
    }

    pub fn lesson_index(&self, language: ContentLanguage, id: &str) -> Option<usize> {
        let ids = match language {
            ContentLanguage::Russian => &self.russian_lesson_ids,
            ContentLanguage::English => &self.english_lesson_ids,
            _ => {
                return self
                    .other_lesson_ids
                    .get(&language)
                    .and_then(|ids| ids.iter().position(|value| value == id));
            }
        };
        ids.iter().position(|value| value == id)
    }

    pub fn lesson_diagnostics(&self) -> &str {
        &self.lesson_diagnostics
    }

    pub fn user_lesson_path(&self) -> Option<&std::path::Path> {
        self.lesson_roots.get(1).map(PathBuf::as_path)
    }

    pub fn lesson_roots(&self) -> &[PathBuf] {
        &self.lesson_roots
    }

    pub fn lessons(&self, language: ContentLanguage) -> &[Exercise] {
        match language {
            ContentLanguage::Russian => &self.russian_lessons,
            ContentLanguage::English => &self.english_lessons,
            _ => self.other_lessons.get(&language).map_or(&[], Vec::as_slice),
        }
    }

    pub fn phrases(&self, language: ContentLanguage) -> &[Exercise] {
        match language {
            ContentLanguage::Russian => &self.russian_phrases,
            ContentLanguage::English => &self.english_phrases,
            _ => &[],
        }
    }

    /// Destination for user phrase batches, when configured.
    pub(crate) fn user_phrase_root(&self) -> Option<&std::path::Path> {
        self.user_phrase_root.as_deref()
    }

    /// Publish one selected phrase file as an independent, atomic batch.
    ///
    /// The caller supplies nonempty individual lines; this does not implement
    /// Stamina's sentence indexing. `identity` must identify the source and
    /// its contents. A committed identity is never silently replaced.
    pub fn import_legacy_phrases(
        &mut self,
        language: ContentLanguage,
        identity: &str,
        phrases: &[String],
    ) -> std::io::Result<LegacyPhraseImport> {
        use std::{
            fs,
            io::{self, Write},
            sync::atomic::{AtomicU64, Ordering},
        };

        let language_name = match language {
            ContentLanguage::Russian => "ru",
            ContentLanguage::English => "en",
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "unsupported phrase language",
                ));
            }
        };
        if identity.len() != 64 || !identity.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid import identity",
            ));
        }
        if phrases.is_empty()
            || phrases
                .iter()
                .any(|p| p.trim().is_empty() || p.contains(['\r', '\n']))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid phrase batch",
            ));
        }
        let root = self.user_phrase_root.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                localization::tr("content.user_data_unavailable"),
            )
        })?;
        let language_dir = root.join(language_name);
        fs::create_dir_all(&language_dir)?;
        let destination = language_dir.join(format!(
            "batch-legacy-{}.txt",
            identity.to_ascii_lowercase()
        ));
        let mut bytes = Vec::new();
        for phrase in phrases {
            writeln!(&mut bytes, "{}", phrase.trim())?;
        }
        static NEXT_IMPORT: AtomicU64 = AtomicU64::new(0);
        let temp = loop {
            let id = NEXT_IMPORT.fetch_add(1, Ordering::Relaxed);
            let candidate =
                language_dir.join(format!(".legacy-{}-{id:016}.tmp", std::process::id()));
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(mut file) => {
                    let result = file.write_all(&bytes).and_then(|()| file.sync_all());
                    drop(file);
                    if let Err(error) = result {
                        let _ = fs::remove_file(&candidate);
                        return Err(error);
                    }
                    break candidate;
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        };
        let published = fs::hard_link(&temp, &destination);
        let _ = fs::remove_file(temp);
        let outcome = match published {
            Ok(()) => LegacyPhraseImport::Imported(phrases.len()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if fs::read(&destination)? == bytes {
                    LegacyPhraseImport::AlreadyPresent
                } else {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "import identity conflicts with existing data",
                    ));
                }
            }
            Err(error) => return Err(error),
        };
        // Another process may have imported this batch after this catalog was
        // loaded. Add it once here as well as when this process creates it.
        if self.loaded_phrase_batches.insert(destination) {
            let (target, count) = match language {
                ContentLanguage::Russian => {
                    (&mut self.russian_phrases, &mut self.direct_phrase_counts[0])
                }
                ContentLanguage::English => {
                    (&mut self.english_phrases, &mut self.direct_phrase_counts[1])
                }
                _ => unreachable!(),
            };
            remove_matching_direct_phrases(target, count, phrases.iter().map(|p| p.trim()));
            target.extend(phrases.iter().map(|phrase| Exercise {
                name: phrase.trim().to_owned(),
                text: phrase_segment(phrase),
            }));
        }
        Ok(outcome)
    }

    /// Persist one UTF-8 phrase batch and publish it atomically. Returns the
    /// number of phrases written. Empty or multiline entries reject the batch.
    pub fn add_user_phrases(
        &mut self,
        language: ContentLanguage,
        phrases: &[String],
    ) -> std::io::Result<usize> {
        if !matches!(
            language,
            ContentLanguage::Russian | ContentLanguage::English
        ) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                localization::tr("mode.empty_phrases"),
            ));
        }
        if phrases.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                localization::tr("content.phrase_batch_empty"),
            ));
        }
        let normalized: Vec<_> = phrases.iter().map(|phrase| phrase.trim()).collect();
        if normalized
            .iter()
            .any(|phrase| phrase.is_empty() || phrase.contains(['\r', '\n']))
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                localization::tr("content.phrase_batch_invalid"),
            ));
        }
        let root = self.user_phrase_root.as_ref().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                localization::tr("content.user_data_unavailable"),
            )
        })?;
        let language_dir = root.join(match language {
            ContentLanguage::Russian => "ru",
            ContentLanguage::English => "en",
            _ => unreachable!(),
        });
        std::fs::create_dir_all(&language_dir)?;
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_BATCH: AtomicU64 = AtomicU64::new(0);
        let published_path = loop {
            let id = NEXT_BATCH.fetch_add(1, Ordering::Relaxed);
            let stem = format!("{}-{id:016}", std::process::id());
            let target_path = language_dir.join(format!("batch-{stem}.txt"));
            let temporary_path = language_dir.join(format!(".batch-{stem}.tmp"));
            let mut file = match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary_path)
            {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            };
            let result = (|| {
                for phrase in &normalized {
                    writeln!(file, "{phrase}")?;
                }
                file.sync_all()?;
                std::fs::hard_link(&temporary_path, &target_path)
            })();
            drop(file);
            let _ = std::fs::remove_file(&temporary_path);
            match result {
                Ok(()) => break target_path,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        };
        self.loaded_phrase_batches.insert(published_path);
        let target = match language {
            ContentLanguage::Russian => &mut self.russian_phrases,
            ContentLanguage::English => &mut self.english_phrases,
            _ => unreachable!(),
        };
        target.extend(normalized.iter().map(|phrase| Exercise {
            name: (*phrase).to_owned(),
            text: phrase_segment(phrase),
        }));
        Ok(normalized.len())
    }

    fn refresh_user_phrases(&mut self) {
        let Some(root) = &self.user_phrase_root else {
            return;
        };
        let [ru_count, en_count] = &mut self.direct_phrase_counts;
        for (language, target, direct_count) in [
            ("ru", &mut self.russian_phrases, ru_count),
            ("en", &mut self.english_phrases, en_count),
        ] {
            let dir = root.join(language);
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            let mut paths: Vec<_> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.extension().is_some_and(|e| e == "txt")
                        && p.file_name()
                            .is_some_and(|n| n.to_string_lossy().starts_with("batch-"))
                })
                .collect();
            paths.sort();
            for path in paths {
                if self.loaded_phrase_batches.contains(&path) {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                if path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("batch-legacy-"))
                {
                    remove_matching_direct_phrases(
                        target,
                        direct_count,
                        text.lines()
                            .filter(|line| !line.trim().is_empty())
                            .map(str::trim),
                    );
                }
                self.loaded_phrase_batches.insert(path);
                for line in text.lines().filter(|line| !line.trim().is_empty()) {
                    target.push(Exercise {
                        name: line.to_owned(),
                        text: phrase_segment(line),
                    });
                }
            }
        }
    }

    pub fn diagnostics(&self) -> &str {
        &self.diagnostics
    }

    #[cfg(test)]
    pub fn keys(&self, language: ContentLanguage) -> &str {
        match language {
            ContentLanguage::Russian => &self.russian_keys,
            ContentLanguage::English => &self.english_keys,
            _ => "",
        }
    }

    /// Return printable system-layout keys with symbols listed in the matching
    /// Stamina `Caps` section removed. `english_layout` is the active OS layout,
    /// independent of the selected lesson/phrase language.
    pub fn all_keys(&self, english_layout: bool) -> String {
        let (keys, caps) = if english_layout {
            (&self.english_keys, &self.english_caps)
        } else {
            (&self.russian_keys, &self.russian_caps)
        };
        keys.chars().filter(|key| !caps.contains(*key)).collect()
    }
}

fn read_caps(path: &std::path::Path) -> std::collections::HashMap<String, String> {
    let Ok(bytes) = std::fs::read(path) else {
        return Default::default();
    };
    let source = stamina_data::decode_legacy(&bytes);
    let mut section = String::new();
    let mut result = std::collections::HashMap::new();
    for line in source.lines().map(str::trim) {
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].to_ascii_lowercase();
        } else if let Some((key, value)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case("Caps")
            && !section.is_empty()
        {
            result.insert(section.clone(), value.trim().to_owned());
        }
    }
    result
}

#[cfg(test)]
fn load_lessons(
    path: &std::path::Path,
    label: &str,
    diagnostics: &mut Vec<String>,
) -> Vec<Exercise> {
    match stamina_data::read_lessons(path) {
        Ok(records) => {
            let exercises: Vec<_> = records
                .into_iter()
                .filter(|record| record.kind == ' ')
                .filter_map(|record| {
                    let text = record.text?;
                    (!text.trim().is_empty()).then_some(Exercise {
                        name: record.name,
                        text,
                    })
                })
                .collect();
            if exercises.is_empty() {
                diagnostics.push(format!(
                    "{label}: no nonempty lessons in {}",
                    path.display()
                ));
                Vec::new()
            } else {
                exercises
            }
        }
        Err(error) => {
            diagnostics.push(format!("{label}: {error}; no content available"));
            Vec::new()
        }
    }
}

fn load_phrases(
    path: &std::path::Path,
    label: &str,
    diagnostics: &mut Vec<String>,
) -> Vec<Exercise> {
    let label = match label {
        "Russian phrases" => localization::tr("content.russian_phrases"),
        "English phrases" => localization::tr("content.english_phrases"),
        _ => label.to_owned(),
    };
    match stamina_data::read_phrases(path) {
        Ok(phrases) => {
            let exercises: Vec<_> = phrases
                .lines
                .into_iter()
                .filter(|line| !line.trim().is_empty())
                .map(|line| Exercise {
                    name: line.clone(),
                    text: phrase_segment(&line),
                })
                .collect();
            if exercises.is_empty() {
                diagnostics.push(localization::format(
                    "content.no_nonempty_phrases",
                    &FormatArgs::new()
                        .insert("label", &label)
                        .insert("path", path.display()),
                ));
                Vec::new()
            } else {
                exercises
            }
        }
        Err(stamina_data::DataError::Io { path, source }) => {
            let error = localization::format(
                "lesson.data.read_error",
                &FormatArgs::new()
                    .insert("path", path)
                    .insert("reason", source),
            );
            diagnostics.push(localization::format(
                "content.unavailable",
                &FormatArgs::new()
                    .insert("label", &label)
                    .insert("error", error),
            ));
            Vec::new()
        }
    }
}

fn phrase_segment(line: &str) -> String {
    let trimmed = line.trim();
    let end = trimmed
        .find(['.', '?', '!'])
        .map(|index| index + 1)
        .unwrap_or(trimmed.len());
    format!("{} ", trimmed[..end].trim_end())
}

/// Imported copies replace only an identical directly loaded source in the
/// in-memory catalog. Both files remain intact; explicit further copies remain.
fn remove_matching_direct_phrases<'a>(
    target: &mut Vec<Exercise>,
    direct_count: &mut usize,
    incoming: impl Iterator<Item = &'a str>,
) {
    if *direct_count != 0
        && target[..*direct_count]
            .iter()
            .map(|entry| entry.name.trim())
            .eq(incoming)
    {
        target.drain(..*direct_count);
        *direct_count = 0;
    }
}

fn user_data_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_DATA_HOME").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/share")))
}

#[cfg(test)]
mod tests {
    use super::{
        ContentCatalog, ContentLanguage, Exercise, LegacyPhraseImport, load_lessons, load_phrases,
        phrase_segment, read_caps,
    };

    #[test]
    fn language_tags_are_normalized_without_equating_portuguese_regions() {
        assert_eq!(
            ContentLanguage::parse(" pt_BR "),
            Some(ContentLanguage::Portuguese)
        );
        assert_eq!(
            ContentLanguage::parse("pt"),
            Some(ContentLanguage::Portuguese)
        );
        assert_eq!(
            ContentLanguage::parse("fr-FR"),
            Some(ContentLanguage::French)
        );
        assert_eq!(ContentLanguage::parse("pt-PT"), None);
    }

    #[test]
    fn unavailable_phrase_language_is_rejected_without_changing_other_languages() {
        let mut catalog = ContentCatalog::fixture();
        let original = catalog.phrases(ContentLanguage::Russian).to_vec();
        let error = catalog
            .add_user_phrases(ContentLanguage::Spanish, &["hola".into()])
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
        assert!(catalog.phrases(ContentLanguage::Spanish).is_empty());
        assert!(catalog.keys(ContentLanguage::Spanish).is_empty());
        assert_eq!(catalog.lesson_id(ContentLanguage::Spanish, 0), None);
        assert_eq!(
            catalog.lesson_index(ContentLanguage::Spanish, "missing"),
            None
        );
        assert_eq!(catalog.phrases(ContentLanguage::Russian), original);
    }
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

    fn temp_file(label: &str) -> PathBuf {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        std::env::temp_dir().join(format!(
            "staminator-content-{label}-{}-{}.tmp",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn empty_catalog_diagnostic_follows_interface_language() {
        crate::localization::set_language("RU");
        let mut catalog = ContentCatalog::fixture_empty();
        assert_eq!(
            catalog.diagnostics(),
            "Нет доступных материалов для тренировки"
        );
        crate::localization::set_language("EN");
        catalog.refresh_diagnostics();
        assert_eq!(catalog.diagnostics(), "No training content is available");
        crate::localization::set_language("RU");
    }

    #[test]
    fn startup_loads_built_in_and_user_lessons_without_changing_user_files() {
        let root = temp_file("startup");
        let built_in = root.join("lessons");
        let user = root.join("user-lessons");
        fs::create_dir_all(&built_in).unwrap();
        fs::create_dir_all(&user).unwrap();
        let content =
            r#"{"version":1,"id":"user.one","title":"One","language":"en","text":"hello"}"#;
        let user_file = user.join("one.json");
        fs::write(&user_file, content).unwrap();
        let catalog =
            ContentCatalog::load_with_roots(&root.join("data"), built_in, Some(user.clone()));
        assert_eq!(catalog.lessons(ContentLanguage::English)[0].text, "hello");
        assert_eq!(catalog.user_lesson_path(), Some(user.as_path()));
        assert_eq!(fs::read_to_string(user_file).unwrap(), content);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn phrase_loader_skips_invalid_utf8_without_hiding_valid_batches() {
        let root = temp_file("phrase-invalid-utf8");
        let language = root.join("ru");
        fs::create_dir_all(&language).unwrap();
        fs::write(language.join("batch-bad.txt"), [0xff]).unwrap();
        fs::write(language.join("batch-good.txt"), "Привет!\n").unwrap();
        let mut catalog = ContentCatalog::fixture_empty();
        catalog.set_phrase_root(root.clone());
        assert_eq!(catalog.phrases(ContentLanguage::Russian).len(), 1);
        assert_eq!(
            catalog.phrases(ContentLanguage::Russian)[0].text,
            "Привет! "
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn legacy_phrase_batch_is_atomic_idempotent_and_persists() {
        let root = temp_file("legacy-phrases");
        let mut catalog = ContentCatalog::fixture_empty();
        catalog.set_phrase_root(root.clone());
        let identity = "ab".repeat(32);
        let phrases = vec![" Привет! ".into(), "Пока.".into()];
        assert_eq!(
            catalog
                .import_legacy_phrases(ContentLanguage::Russian, &identity, &phrases)
                .unwrap(),
            LegacyPhraseImport::Imported(2)
        );
        assert_eq!(
            catalog
                .import_legacy_phrases(ContentLanguage::Russian, &identity, &phrases)
                .unwrap(),
            LegacyPhraseImport::AlreadyPresent
        );
        assert_eq!(catalog.phrases(ContentLanguage::Russian).len(), 2);
        let error = catalog
            .import_legacy_phrases(
                ContentLanguage::Russian,
                &identity,
                &["Другой текст".into()],
            )
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(catalog.phrases(ContentLanguage::Russian).len(), 2);
        let mut reopened = ContentCatalog::fixture_empty();
        reopened.set_phrase_root(root.clone());
        assert_eq!(
            reopened.phrases(ContentLanguage::Russian),
            catalog.phrases(ContentLanguage::Russian)
        );
        assert_eq!(fs::read_dir(root.join("ru")).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn legacy_phrase_batch_notices_import_from_another_catalog_once() {
        let root = temp_file("legacy-phrases-concurrent");
        let mut first = ContentCatalog::fixture_empty();
        let mut second = ContentCatalog::fixture_empty();
        first.set_phrase_root(root.clone());
        second.set_phrase_root(root.clone());
        let identity = "de".repeat(32);
        let phrases = vec!["Hello.".into()];
        assert_eq!(
            first
                .import_legacy_phrases(ContentLanguage::English, &identity, &phrases)
                .unwrap(),
            LegacyPhraseImport::Imported(1)
        );
        assert_eq!(
            second
                .import_legacy_phrases(ContentLanguage::English, &identity, &phrases)
                .unwrap(),
            LegacyPhraseImport::AlreadyPresent
        );
        assert_eq!(second.phrases(ContentLanguage::English).len(), 1);
        second.refresh_user_phrases();
        assert_eq!(second.phrases(ContentLanguage::English).len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn imported_legacy_batch_replaces_identical_direct_source_only_in_memory() {
        let root = temp_file("legacy-phrase-direct");
        let data = root.join("data");
        let phrases = root.join("phrases");
        fs::create_dir_all(&data).unwrap();
        let original = data.join("phrases.en");
        fs::write(&original, " Hello! \r\nWorld.\r\n").unwrap();
        let mut catalog = ContentCatalog::load_from(&data);
        catalog.set_phrase_root(phrases.clone());
        let id = "ab".repeat(32);
        let lines = vec!["Hello!".into(), "World.".into()];
        assert_eq!(catalog.phrases(ContentLanguage::English).len(), 2);
        catalog
            .import_legacy_phrases(ContentLanguage::English, &id, &lines)
            .unwrap();
        assert_eq!(catalog.phrases(ContentLanguage::English).len(), 2);
        catalog.refresh_user_phrases();
        assert_eq!(catalog.phrases(ContentLanguage::English).len(), 2);
        let mut reopened = ContentCatalog::load_from(&data);
        reopened.set_phrase_root(phrases.clone());
        assert_eq!(reopened.phrases(ContentLanguage::English).len(), 2);
        assert_eq!(
            fs::read_to_string(&original).unwrap(),
            " Hello! \r\nWorld.\r\n"
        );
        assert_eq!(fs::read_dir(phrases.join("en")).unwrap().count(), 1);
        // An explicitly requested second copy remains visible as a second copy.
        catalog
            .import_legacy_phrases(ContentLanguage::English, &"cd".repeat(32), &lines)
            .unwrap();
        assert_eq!(catalog.phrases(ContentLanguage::English).len(), 4);
        let mut reopened = ContentCatalog::load_from(&data);
        reopened.set_phrase_root(phrases.clone());
        assert_eq!(reopened.phrases(ContentLanguage::English).len(), 4);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn different_imported_phrase_batch_does_not_hide_direct_source() {
        let root = temp_file("legacy-phrase-different");
        let data = root.join("data");
        let phrases = root.join("phrases");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("phrases.ru"), "Первая.\n").unwrap();
        let mut catalog = ContentCatalog::load_from(&data);
        catalog.set_phrase_root(phrases.clone());
        catalog
            .import_legacy_phrases(
                ContentLanguage::Russian,
                &"34".repeat(32),
                &["Вторая.".into()],
            )
            .unwrap();
        assert_eq!(
            catalog
                .phrases(ContentLanguage::Russian)
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            ["Первая.", "Вторая."]
        );
        let mut reopened = ContentCatalog::load_from(&data);
        reopened.set_phrase_root(phrases.clone());
        assert_eq!(reopened.phrases(ContentLanguage::Russian).len(), 2);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn legacy_phrase_batch_rejects_bad_input_without_creating_files() {
        let root = temp_file("legacy-phrase-bad");
        let mut catalog = ContentCatalog::fixture_empty();
        catalog.set_phrase_root(root.clone());
        let id = "c".repeat(64);
        assert!(
            catalog
                .import_legacy_phrases(ContentLanguage::Spanish, &id, &["hola".into()])
                .is_err()
        );
        assert!(
            catalog
                .import_legacy_phrases(ContentLanguage::English, "../bad", &["hello".into()])
                .is_err()
        );
        assert!(
            catalog
                .import_legacy_phrases(ContentLanguage::English, &id, &[])
                .is_err()
        );
        assert!(
            catalog
                .import_legacy_phrases(ContentLanguage::English, &id, &["a\nb".into()])
                .is_err()
        );
        assert!(!root.exists());
        assert!(catalog.phrases(ContentLanguage::English).is_empty());
    }

    #[test]
    fn legacy_phrase_import_can_retry_after_destination_directory_is_repaired() {
        let root = temp_file("legacy-phrases-retry");
        fs::create_dir_all(&root).unwrap();
        // A regular file at the language directory prevents publication.
        let blocked = root.join("en");
        fs::write(&blocked, b"keep").unwrap();
        let mut catalog = ContentCatalog::fixture_empty();
        catalog.set_phrase_root(root.clone());
        let identity = "bd".repeat(32);
        let phrases = vec!["Hello!".into()];
        assert!(
            catalog
                .import_legacy_phrases(ContentLanguage::English, &identity, &phrases)
                .is_err()
        );
        assert!(catalog.phrases(ContentLanguage::English).is_empty());
        assert_eq!(fs::read(&blocked).unwrap(), b"keep");
        fs::remove_file(&blocked).unwrap();
        assert_eq!(
            catalog
                .import_legacy_phrases(ContentLanguage::English, &identity, &phrases)
                .unwrap(),
            LegacyPhraseImport::Imported(1)
        );
        assert_eq!(catalog.phrases(ContentLanguage::English).len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn legacy_phrase_conflict_preserves_existing_batch_and_removes_temporary_file() {
        let root = temp_file("legacy-phrase-conflict");
        let language_dir = root.join("ru");
        fs::create_dir_all(&language_dir).unwrap();
        let identity = "cd".repeat(32);
        let destination = language_dir.join(format!("batch-legacy-{identity}.txt"));
        fs::write(&destination, "Сохранить!\n").unwrap();
        let mut catalog = ContentCatalog::fixture_empty();
        catalog.set_phrase_root(root.clone());
        assert_eq!(catalog.phrases(ContentLanguage::Russian).len(), 1);
        assert_eq!(
            catalog
                .import_legacy_phrases(ContentLanguage::Russian, &identity, &["Другое!".into()])
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read_to_string(&destination).unwrap(), "Сохранить!\n");
        assert_eq!(fs::read_dir(&language_dir).unwrap().count(), 1);
        assert_eq!(catalog.phrases(ContentLanguage::Russian).len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unreadable_phrase_batch_can_be_reloaded_after_repair() {
        let root = temp_file("legacy-phrase-reload");
        let language_dir = root.join("en");
        fs::create_dir_all(&language_dir).unwrap();
        let destination = language_dir.join(format!("batch-legacy-{}.txt", "ef".repeat(32)));
        fs::write(&destination, [0xff]).unwrap();
        let mut catalog = ContentCatalog::fixture_empty();
        catalog.set_phrase_root(root.clone());
        assert!(catalog.phrases(ContentLanguage::English).is_empty());
        fs::write(&destination, "Repaired.\n").unwrap();
        catalog.refresh_user_phrases();
        assert_eq!(
            catalog.phrases(ContentLanguage::English)[0].text,
            "Repaired. "
        );
        catalog.refresh_user_phrases();
        assert_eq!(catalog.phrases(ContentLanguage::English).len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn phrase_batch_identity_is_case_insensitive_and_scoped_to_language() {
        let root = temp_file("legacy-phrase-identity");
        let mut catalog = ContentCatalog::fixture_empty();
        catalog.set_phrase_root(root.clone());
        let lower = "ac".repeat(32);
        let upper = lower.to_ascii_uppercase();
        assert_eq!(
            catalog
                .import_legacy_phrases(ContentLanguage::Russian, &lower, &["Привет.".into()])
                .unwrap(),
            LegacyPhraseImport::Imported(1)
        );
        assert_eq!(
            catalog
                .import_legacy_phrases(ContentLanguage::Russian, &upper, &["Привет.".into()])
                .unwrap(),
            LegacyPhraseImport::AlreadyPresent
        );
        assert_eq!(
            catalog
                .import_legacy_phrases(ContentLanguage::English, &upper, &["Hello.".into()])
                .unwrap(),
            LegacyPhraseImport::Imported(1)
        );
        let mut reopened = ContentCatalog::fixture_empty();
        reopened.set_phrase_root(root.clone());
        assert_eq!(reopened.phrases(ContentLanguage::Russian).len(), 1);
        assert_eq!(reopened.phrases(ContentLanguage::English).len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn user_phrases_are_saved_as_utf8_and_loaded_into_catalog() {
        let root = temp_file("user-phrases");
        let mut catalog = ContentCatalog::fixture();
        catalog.user_phrase_root = Some(root.join("phrases"));
        let language_dir = root.join("phrases/ru");
        fs::create_dir_all(&language_dir).unwrap();
        let stale_batch = language_dir.join(format!("batch-{}-{:016}.txt", std::process::id(), 0));
        let stale_temp = language_dir.join(format!(".batch-{}-{:016}.tmp", std::process::id(), 0));
        fs::write(&stale_batch, "keep me\n").unwrap();
        fs::write(&stale_temp, "stale temp\n").unwrap();
        assert!(
            catalog
                .add_user_phrases(ContentLanguage::Russian, &[])
                .is_err()
        );
        assert!(
            catalog
                .add_user_phrases(
                    ContentLanguage::Russian,
                    &["ok".into(), "two\nlines".into()]
                )
                .is_err()
        );
        assert!(catalog.phrases(ContentLanguage::Russian).len() == 2);
        let added = catalog
            .add_user_phrases(
                ContentLanguage::Russian,
                &["Привет, мир!".into(), "Пока!".into()],
            )
            .unwrap();
        assert_eq!(added, 2);
        assert_eq!(
            catalog
                .phrases(ContentLanguage::Russian)
                .last()
                .unwrap()
                .text,
            "Пока! "
        );
        let mut reopened = ContentCatalog::fixture();
        reopened.user_phrase_root = Some(root.join("phrases"));
        reopened.refresh_user_phrases();
        assert_eq!(
            reopened
                .phrases(ContentLanguage::Russian)
                .last()
                .unwrap()
                .name,
            "Пока!"
        );
        let batch_files: Vec<_> = fs::read_dir(root.join("phrases/ru"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("batch-"))
            })
            .collect();
        assert_eq!(batch_files.len(), 2);
        assert_eq!(fs::read_to_string(&stale_batch).unwrap(), "keep me\n");
        assert_eq!(fs::read_to_string(&stale_temp).unwrap(), "stale temp\n");
        let published = batch_files
            .iter()
            .find(|path| **path != stale_batch)
            .unwrap();
        assert_eq!(
            fs::read_to_string(published).unwrap(),
            "Привет, мир!\nПока!\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn adding_english_phrases_trims_entries_and_reports_unavailable_storage() {
        let mut without_storage = ContentCatalog::fixture();
        assert_eq!(
            without_storage
                .add_user_phrases(ContentLanguage::English, &["hello".into()])
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );

        let root = temp_file("english-user-phrases");
        let mut catalog = ContentCatalog::fixture();
        catalog.set_phrase_root(root.clone());
        assert_eq!(
            catalog
                .add_user_phrases(
                    ContentLanguage::English,
                    &["  Hello there! More text  ".into(), "  Plain text  ".into()],
                )
                .unwrap(),
            2
        );
        let phrases = catalog.phrases(ContentLanguage::English);
        assert_eq!(phrases[2].name, "Hello there! More text");
        assert_eq!(phrases[2].text, "Hello there! ");
        assert_eq!(phrases[3].text, "Plain text ");

        let mut reopened = ContentCatalog::fixture();
        reopened.set_phrase_root(root.clone());
        assert_eq!(reopened.phrases(ContentLanguage::English).len(), 4);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stored_unknown_language_remains_retrievable_without_becoming_an_exercise() {
        let mut catalog = ContentCatalog::fixture();
        let unsupported = stamina_data::storage::LessonDocument {
            version: 1,
            id: "unsupported".into(),
            title: "French lesson".into(),
            language: "fr-FR".into(),
            description: None,
            text: "bonjour".into(),
        };
        catalog.set_stored_lessons(vec![(unsupported.clone(), false)]);

        assert_eq!(catalog.stored_lessons(), &[(unsupported.clone(), false)]);
        assert_eq!(
            catalog.lesson_document("unsupported"),
            Some((&unsupported, false))
        );
        assert!(catalog.lesson_document("missing").is_none());
        assert!(catalog.lessons(ContentLanguage::Russian).is_empty());
        assert!(catalog.lessons(ContentLanguage::English).is_empty());
        assert_eq!(catalog.lesson_id(ContentLanguage::Russian, 0), None);
        assert_eq!(
            catalog.lesson_index(ContentLanguage::English, "unsupported"),
            None
        );
        assert_eq!(catalog.user_lesson_path(), None);
    }

    #[test]
    fn refreshing_startup_diagnostics_rerenders_file_and_lesson_errors() {
        crate::localization::set_language("RU");
        let root = temp_file("diagnostics-refresh");
        let data = root.join("Data");
        let lessons = root.join("lessons");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&lessons).unwrap();
        fs::write(lessons.join("broken.json"), "{broken").unwrap();

        let mut catalog = ContentCatalog::load_from(&data);
        catalog.set_lesson_roots(vec![lessons]);
        let phrases_before = catalog.phrases(ContentLanguage::Russian).to_vec();
        assert!(catalog.diagnostics().contains("Русские фразы"));
        assert!(catalog.lesson_diagnostics().contains("broken.json"));

        crate::localization::set_language("EN");
        catalog.refresh_diagnostics();
        assert!(catalog.diagnostics().contains("Russian phrases"));
        assert!(catalog.lesson_diagnostics().contains("broken.json"));
        assert_eq!(catalog.phrases(ContentLanguage::Russian), phrases_before);

        fs::remove_dir_all(root).unwrap();
        crate::localization::set_language("RU");
    }

    #[test]
    fn refresh_filters_languages_and_removes_conflicting_lessons() {
        let root = temp_file("json-catalog");
        let built_in = root.join("built-in");
        let user = root.join("user");
        fs::create_dir_all(&built_in).unwrap();
        fs::create_dir_all(&user).unwrap();
        let json = |id: &str, language: &str| {
            format!(
                r#"{{"version":1,"id":"{id}","title":"{id}","language":"{language}","text":"abc"}}"#
            )
        };
        fs::write(built_in.join("en.json"), json("english", "en-US")).unwrap();
        fs::write(built_in.join("fr.json"), json("french", "fr")).unwrap();
        fs::write(user.join("ru.json"), json("russian", "ru-RU")).unwrap();
        let mut catalog = ContentCatalog::fixture();
        catalog.set_lesson_roots(vec![built_in.clone(), user.clone()]);
        assert_eq!(
            catalog.lesson_id(ContentLanguage::English, 0),
            Some("english")
        );
        assert_eq!(
            catalog.lesson_index(ContentLanguage::Russian, "russian"),
            Some(0)
        );
        assert_eq!(catalog.lessons(ContentLanguage::English).len(), 1);
        assert!(catalog.lesson_document("english").unwrap().1);
        assert!(!catalog.lesson_document("russian").unwrap().1);
        fs::write(user.join("duplicate.json"), json("english", "en")).unwrap();
        catalog.refresh_lessons();
        assert!(catalog.lessons(ContentLanguage::English).is_empty());
        assert!(catalog.lesson_diagnostics().contains("duplicate.json"));
        assert_eq!(catalog.lessons(ContentLanguage::Russian).len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stored_lessons_update_catalog_and_keep_documents_and_origin() {
        let mut catalog = ContentCatalog::fixture();
        let user = stamina_data::storage::LessonDocument {
            version: 1,
            id: "db-user".into(),
            title: "DB lesson".into(),
            language: "ru-RU".into(),
            description: Some("description".into()),
            text: "фыва".into(),
        };
        let built_in = stamina_data::storage::LessonDocument {
            version: 1,
            id: "db-built-in".into(),
            title: "Built in".into(),
            language: "en".into(),
            description: None,
            text: "asdf".into(),
        };
        catalog.set_stored_lessons(vec![(user.clone(), false), (built_in, true)]);
        assert_eq!(catalog.lessons(ContentLanguage::Russian)[0].text, "фыва");
        assert_eq!(
            catalog.lessons(ContentLanguage::English)[0].name,
            "Built in"
        );
        assert_eq!(catalog.lesson_document("db-user"), Some((&user, false)));
        assert_eq!(
            catalog.lesson_id(ContentLanguage::English, 0),
            Some("db-built-in")
        );
    }

    #[test]
    fn database_catalog_keeps_file_errors_until_the_files_are_refreshed() {
        let root = temp_file("database-diagnostics");
        fs::create_dir_all(&root).unwrap();
        let broken = root.join("broken.json");
        fs::write(&broken, "{not valid json}").unwrap();
        let mut catalog = ContentCatalog::fixture_empty();
        catalog.set_lesson_roots(vec![root.clone()]);
        assert!(catalog.lesson_diagnostics().contains("broken.json"));
        let lesson = stamina_data::storage::LessonDocument {
            version: 1,
            id: "saved".into(),
            title: "Saved".into(),
            language: "en".into(),
            description: None,
            text: "text".into(),
        };
        catalog.set_stored_lessons(vec![(lesson, true)]);
        assert_eq!(catalog.lessons(ContentLanguage::English)[0].name, "Saved");
        assert!(catalog.lesson_diagnostics().contains("broken.json"));
        fs::remove_file(broken).unwrap();
        catalog.refresh_lessons();
        assert!(catalog.lesson_diagnostics().is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lesson_groups_are_loaded_by_id_and_used_for_stored_lessons() {
        let root = temp_file("lesson-groups");
        let builtin = root.join("builtin");
        let grouped = builtin.join("Basics").join("Home row");
        fs::create_dir_all(&grouped).unwrap();
        fs::write(
            grouped.join("lesson.json"),
            r#"{"version":1,"id":"grouped.lesson","title":"First","language":"en","text":"asdf"}"#,
        )
        .unwrap();

        let mut catalog = ContentCatalog::fixture();
        catalog.set_lesson_roots(vec![builtin]);
        let expected_group = PathBuf::from("Basics")
            .join("Home row")
            .display()
            .to_string();
        assert_eq!(
            catalog
                .lesson_groups()
                .get("grouped.lesson")
                .map(String::as_str),
            Some(expected_group.as_str())
        );
        assert_eq!(
            catalog.lessons(ContentLanguage::English)[0].name,
            format!("{expected_group} / First")
        );

        let lesson = stamina_data::storage::LessonDocument {
            version: 1,
            id: "grouped.lesson".into(),
            title: "First updated".into(),
            language: "en".into(),
            description: None,
            text: "asdf".into(),
        };
        catalog.set_stored_lessons(vec![(lesson, true)]);
        assert_eq!(
            catalog.lessons(ContentLanguage::English)[0].name,
            format!("{expected_group} / First updated")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn set_lesson_groups_replaces_map_and_refreshes_stored_names() {
        let mut catalog = ContentCatalog::fixture();
        let mut groups = std::collections::HashMap::new();
        groups.insert("db-user".into(), "Imported".into());
        catalog.set_lesson_groups(groups);
        let lesson = stamina_data::storage::LessonDocument {
            version: 1,
            id: "db-user".into(),
            title: "Stored lesson".into(),
            language: "ru".into(),
            description: None,
            text: "фыва".into(),
        };
        catalog.set_stored_lessons(vec![(lesson, false)]);
        assert_eq!(
            catalog.lessons(ContentLanguage::Russian)[0].name,
            "Imported / Stored lesson"
        );
        assert_eq!(
            catalog.lesson_groups().get("db-user").map(String::as_str),
            Some("Imported")
        );
    }

    #[test]
    fn takes_first_sentence_and_one_following_space() {
        assert_eq!(phrase_segment("  First. Second!  "), "First. ");
        assert_eq!(phrase_segment("Без знака"), "Без знака ");
    }

    #[test]
    fn catalog_loads_available_data_and_reports_missing_files() {
        crate::localization::set_language("RU");
        let root = temp_file("catalog");
        let data = root.join("Data");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("lessons.ru"), "[#] RU\r\nтест\r\n").unwrap();
        fs::write(data.join("phrases.en"), "First. Next!\r\n").unwrap();
        fs::write(
            root.join("Layouts.ini"),
            "[LAYOUTS]\n00000419=ru,ru,Russian,abc\n00000409=en,us,English,xyz\n",
        )
        .unwrap();

        let catalog = ContentCatalog::load_from(&data);
        assert!(catalog.lessons(ContentLanguage::Russian).is_empty());
        assert!(catalog.lessons(ContentLanguage::English).is_empty());
        assert_eq!(catalog.phrases(ContentLanguage::English)[0].text, "First. ");
        assert!(catalog.phrases(ContentLanguage::Russian).is_empty());
        assert_eq!(catalog.keys(ContentLanguage::Russian), "abc");
        assert_eq!(catalog.keys(ContentLanguage::English), "xyz");
        assert!(catalog.diagnostics().contains("Русские фразы"));

        fs::remove_file(data.join("lessons.ru")).unwrap();
        fs::remove_file(data.join("phrases.en")).unwrap();
        fs::remove_file(root.join("Layouts.ini")).unwrap();
        fs::remove_dir(data).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn load_lessons_keeps_only_named_nonempty_lesson_records() {
        let path = temp_file("lessons-filter");
        fs::write(
            &path,
            "[#]>Menu\r\nmenu body\r\n[#] Visible\r\nabc\r\n[#] Empty\r\n \r\n[#]-Separator\r\n[#]No body",
        )
        .unwrap();
        let mut diagnostics = Vec::new();

        let lessons = load_lessons(&path, "test lessons", &mut diagnostics);

        assert_eq!(
            lessons,
            [Exercise {
                name: "Visible".into(),
                text: "abc".into()
            }]
        );
        assert!(diagnostics.is_empty());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn load_lessons_returns_empty_and_diagnostic_for_missing_or_empty_file() {
        let missing = temp_file("lessons-missing");
        let empty = temp_file("lessons-empty");
        fs::write(&empty, "[#]>Only a submenu\r\nbody\r\n[#] Blank\r\n \r\n").unwrap();
        let mut missing_diagnostics = Vec::new();
        assert_eq!(
            load_lessons(&missing, "test lessons", &mut missing_diagnostics,),
            []
        );
        assert!(missing_diagnostics[0].contains("test lessons:"));
        assert!(missing_diagnostics[0].contains("no content available"));

        let mut empty_diagnostics = Vec::new();
        assert_eq!(
            load_lessons(&empty, "test lessons", &mut empty_diagnostics,),
            []
        );
        assert!(empty_diagnostics[0].contains("no nonempty lessons"));
        fs::remove_file(empty).unwrap();
    }

    #[test]
    fn load_phrases_filters_blank_lines_and_builds_exercises() {
        let path = temp_file("phrases-filter");
        fs::write(
            &path,
            "  First sentence. Second sentence!  \r\n \r\nNo punctuation\n",
        )
        .unwrap();
        let mut diagnostics = Vec::new();

        let phrases = load_phrases(&path, "test phrases", &mut diagnostics);

        assert_eq!(
            phrases,
            [
                Exercise {
                    name: "  First sentence. Second sentence!  ".into(),
                    text: "First sentence. ".into()
                },
                Exercise {
                    name: "No punctuation".into(),
                    text: "No punctuation ".into()
                },
            ]
        );
        assert!(diagnostics.is_empty());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn load_phrases_returns_empty_and_diagnostic_for_missing_or_empty_file() {
        crate::localization::set_language("RU");
        let missing = temp_file("phrases-missing");
        let empty = temp_file("phrases-empty");
        fs::write(&empty, " \r\n\t\n").unwrap();

        let mut missing_diagnostics = Vec::new();
        assert_eq!(
            load_phrases(&missing, "test phrases", &mut missing_diagnostics,),
            []
        );
        assert!(missing_diagnostics[0].contains("материалы недоступны"));

        let mut empty_diagnostics = Vec::new();
        assert_eq!(
            load_phrases(&empty, "test phrases", &mut empty_diagnostics,),
            []
        );
        assert!(empty_diagnostics[0].contains("нет непустых фраз"));
        fs::remove_file(empty).unwrap();
    }

    #[test]
    fn all_keys_uses_system_layout_and_removes_caps_symbols() {
        let catalog = ContentCatalog::fixture();
        assert_eq!(catalog.all_keys(true), "asdfjkl;");
        assert_eq!(catalog.all_keys(false), "фывапролдж");
    }

    #[test]
    fn reads_caps_by_layout_extension_and_keeps_empty_when_content_is_absent() {
        let path = temp_file("caps");
        fs::write(
            &path,
            "[LAYOUTS]\n00000409=en,us,English,abcABC\n00000419=ru,ru,Russian,абвАБВ\n[EN]\nCaps=ABC\n[RU]\nCaps=АБВ\n",
        )
        .unwrap();
        let caps = read_caps(&path);
        assert_eq!(caps.get("en").map(String::as_str), Some("ABC"));
        assert_eq!(caps.get("ru").map(String::as_str), Some("АБВ"));
        fs::remove_file(path).unwrap();

        let missing_path = temp_file("caps-absent");
        let mut diagnostics = Vec::new();
        let lessons = load_lessons(&missing_path, "Russian lessons", &mut diagnostics);
        assert!(lessons.is_empty());
        assert!(diagnostics[0].contains("no content available"));
    }
}
