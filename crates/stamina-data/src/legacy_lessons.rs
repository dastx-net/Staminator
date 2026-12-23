//! Prepare selected Stamina lessons for import without modifying storage.

use crate::{
    legacy_content::{Content, ContentFile},
    validate_json_lesson_typed, JsonLesson,
};
use std::{collections::HashSet, path::PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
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

impl Language {
    fn tag(self) -> &'static str {
        match self {
            Self::Russian => "ru",
            Self::English => "en",
            Self::Spanish => "es",
            Self::Arabic => "ar",
            Self::French => "fr",
            Self::Portuguese => "pt-BR",
            Self::German => "de",
            Self::Italian => "it",
            Self::Turkish => "tr",
            Self::Persian => "fa",
        }
    }
}

/// Only files supplied here are converted. Language is an explicit user choice.
pub struct Selection<'a> {
    pub file: &'a ContentFile,
    pub language: Language,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkipReason {
    EmptyName,
    EmptyText,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skipped {
    pub path: PathBuf,
    /// Zero-based record index in the source file.
    pub index: usize,
    pub reason: SkipReason,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prepared {
    pub lessons: Vec<JsonLesson>,
    pub skipped: Vec<Skipped>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrepareError {
    NotLessons(PathBuf),
    DuplicateSelection(PathBuf),
    InvalidId { path: PathBuf, index: usize },
    DuplicateId(String),
}

/// Assign one new ID per valid lesson. The caller must also check IDs against
/// the destination catalog. Menu markers are ignored; invalid lessons are reported.
pub fn prepare<F>(selections: &[Selection<'_>], mut id_for: F) -> Result<Prepared, PrepareError>
where
    F: FnMut(&ContentFile, usize) -> String,
{
    let mut result = Prepared {
        lessons: Vec::new(),
        skipped: Vec::new(),
    };
    let mut paths = HashSet::new();
    let mut ids = HashSet::new();
    for selection in selections {
        let file = selection.file;
        if !paths.insert(&file.path) {
            return Err(PrepareError::DuplicateSelection(file.path.clone()));
        }
        let Content::Lessons(records) = &file.content else {
            return Err(PrepareError::NotLessons(file.path.clone()));
        };
        for (index, record) in records.iter().enumerate() {
            if record.kind != ' '
                && !(record.kind == '>'
                    && record
                        .text
                        .as_deref()
                        .is_some_and(|text| !text.trim().is_empty()))
            {
                continue;
            }
            let reason = if record.name.trim().is_empty() {
                Some(SkipReason::EmptyName)
            } else if record
                .text
                .as_deref()
                .is_none_or(|text| text.trim().is_empty())
            {
                Some(SkipReason::EmptyText)
            } else {
                None
            };
            if let Some(reason) = reason {
                result.skipped.push(Skipped {
                    path: file.path.clone(),
                    index,
                    reason,
                });
                continue;
            }
            let id = id_for(file, index);
            let document = JsonLesson {
                version: 1,
                id: id.clone(),
                title: record.name.clone(),
                language: selection.language.tag().into(),
                description: Some(format!("Stamina layout: {}", file.layouts.join(", "))),
                text: record.text.clone().unwrap_or_default(),
            };
            if validate_json_lesson_typed(&document).is_err() {
                return Err(PrepareError::InvalidId {
                    path: file.path.clone(),
                    index,
                });
            }
            if !ids.insert(id.clone()) {
                return Err(PrepareError::DuplicateId(id));
            }
            result.lessons.push(document);
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Lesson, Phrases};

    fn fixture() -> ContentFile {
        ContentFile {
            path: "Data/lessons.ru".into(),
            extension: "ru".into(),
            layouts: vec!["00000419".into()],
            content: Content::Lessons(vec![
                Lesson {
                    kind: '>',
                    name: "Group".into(),
                    text: None,
                },
                Lesson {
                    kind: ' ',
                    name: "Урок".into(),
                    text: Some("текст".into()),
                },
                Lesson {
                    kind: ' ',
                    name: "".into(),
                    text: Some("abc".into()),
                },
                Lesson {
                    kind: ' ',
                    name: "Empty".into(),
                    text: None,
                },
            ]),
        }
    }

    #[test]
    fn preserves_all_supported_lesson_languages() {
        let file = fixture();
        for (language, expected) in [
            (Language::Russian, "ru"),
            (Language::English, "en"),
            (Language::Spanish, "es"),
            (Language::Arabic, "ar"),
            (Language::French, "fr"),
            (Language::Portuguese, "pt-BR"),
            (Language::German, "de"),
            (Language::Italian, "it"),
            (Language::Turkish, "tr"),
            (Language::Persian, "fa"),
        ] {
            let prepared = prepare(
                &[Selection {
                    file: &file,
                    language,
                }],
                |_, i| format!("lesson-{i}"),
            )
            .unwrap();
            assert_eq!(prepared.lessons[0].language, expected);
        }
    }

    #[test]
    fn prepares_only_selected_lessons_with_origin_and_skips_invalid() {
        let file = fixture();
        let prepared = prepare(
            &[Selection {
                file: &file,
                language: Language::Russian,
            }],
            |_, index| format!("id-{index}"),
        )
        .unwrap();
        assert_eq!(prepared.lessons.len(), 1);
        let lesson = &prepared.lessons[0];
        assert_eq!(
            (
                &*lesson.id,
                &*lesson.title,
                &*lesson.language,
                &*lesson.text
            ),
            ("id-1", "Урок", "ru", "текст")
        );
        assert!(lesson.description.as_ref().unwrap().contains("00000419"));
        assert_eq!(
            prepared
                .skipped
                .iter()
                .map(|s| (&s.reason, s.index))
                .collect::<Vec<_>>(),
            [(&SkipReason::EmptyName, 2), (&SkipReason::EmptyText, 3)]
        );
        assert!(prepare(&[], |_, _| unreachable!())
            .unwrap()
            .lessons
            .is_empty());
    }

    #[test]
    fn rejects_duplicate_selection_invalid_ids_and_nonlesson_files() {
        let file = fixture();
        let choose = || Selection {
            file: &file,
            language: Language::English,
        };
        assert!(matches!(
            prepare(&[choose(), choose()], |_, _| "id".into()),
            Err(PrepareError::DuplicateSelection(_))
        ));
        assert!(matches!(
            prepare(&[choose()], |_, _| " ".into()),
            Err(PrepareError::InvalidId { .. })
        ));
        let mut another = file.clone();
        another.path = "Data/lessons.us".into();
        assert!(matches!(
            prepare(
                &[
                    choose(),
                    Selection {
                        file: &another,
                        language: Language::English
                    }
                ],
                |_, _| "same".into()
            ),
            Err(PrepareError::DuplicateId(_))
        ));
        another.content = Content::Phrases(Phrases {
            raw: "a".into(),
            lines: vec!["a".into()],
        });
        assert!(matches!(
            prepare(
                &[Selection {
                    file: &another,
                    language: Language::English
                }],
                |_, _| "id".into()
            ),
            Err(PrepareError::NotLessons(_))
        ));
    }
}
