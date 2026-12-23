//! Read-only inspection of lesson and phrase files from a Stamina installation.

use crate::{parse_layouts, parse_lessons, parse_phrases, Layout, Lesson, Phrases};
use std::{
    fmt, fs, io,
    path::{Path, PathBuf},
};

/// The user chooses the encoding; no automatic guessing or replacement is performed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    Windows1251,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IssueKind {
    Read(String),
    InvalidEncoding,
    InvalidLessons,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Issue {
    pub path: PathBuf,
    pub kind: IssueKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Lessons(Vec<Lesson>),
    Phrases(Phrases),
}

/// One source file and all layout codes that refer to its extension.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentFile {
    pub path: PathBuf,
    pub extension: String,
    pub layouts: Vec<String>,
    pub content: Content,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    pub layouts: Vec<Layout>,
    pub files: Vec<ContentFile>,
    pub issues: Vec<Issue>,
}

#[derive(Debug)]
pub enum PreviewError {
    Read { path: PathBuf, source: io::Error },
    InvalidEncoding { path: PathBuf },
    InvalidLayouts { path: PathBuf },
}

impl fmt::Display for PreviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, source } => write!(f, "{}: {source}", path.display()),
            Self::InvalidEncoding { path } => write!(f, "invalid encoding: {}", path.display()),
            Self::InvalidLayouts { path } => write!(f, "no valid layouts: {}", path.display()),
        }
    }
}
impl std::error::Error for PreviewError {}

/// Decode strictly, rejecting even undefined Windows-1251 bytes.
pub fn decode(bytes: &[u8], encoding: Encoding) -> Option<String> {
    match encoding {
        Encoding::Utf8 => std::str::from_utf8(bytes)
            .ok()
            .map(|s| s.trim_start_matches('\u{feff}').to_owned()),
        Encoding::Windows1251 if bytes.contains(&0x98) => None,
        Encoding::Windows1251 => encoding_rs::WINDOWS_1251
            .decode_without_bom_handling_and_without_replacement(bytes)
            .map(|s| s.into_owned()),
    }
}

/// Inspect known files without creating or changing anything in the source directory.
/// Unsupported files and absent optional files are left untouched.
pub fn inspect(root: &Path, encoding: Encoding) -> Result<Preview, PreviewError> {
    let layouts_path = root.join("Layouts.ini");
    let bytes = fs::read(&layouts_path).map_err(|source| PreviewError::Read {
        path: layouts_path.clone(),
        source,
    })?;
    let text = decode(&bytes, encoding).ok_or_else(|| PreviewError::InvalidEncoding {
        path: layouts_path.clone(),
    })?;
    let layouts = parse_layouts(&text);
    if layouts.is_empty() {
        return Err(PreviewError::InvalidLayouts { path: layouts_path });
    }
    let data_dir = root.join("Data");
    let entries = fs::read_dir(&data_dir).map_err(|source| PreviewError::Read {
        path: data_dir,
        source,
    })?;
    let mut paths = Vec::new();
    let mut issues = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => paths.push(entry.path()),
            Err(error) => issues.push(Issue {
                path: root.join("Data"),
                kind: IssueKind::Read(error.to_string()),
            }),
        }
    }
    paths.sort();
    let mut files = Vec::new();
    for path in paths {
        if path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some((prefix, extension)) = name.split_once('.') else {
            continue;
        };
        if extension.is_empty()
            || !(prefix.eq_ignore_ascii_case("lessons") || prefix.eq_ignore_ascii_case("phrases"))
        {
            continue;
        }
        let is_lesson = prefix.eq_ignore_ascii_case("lessons");
        let extension = extension.to_owned();
        let codes: Vec<_> = layouts
            .iter()
            .filter(|layout| {
                let ext = if is_lesson {
                    &layout.lesson_extension
                } else {
                    &layout.phrase_extension
                };
                ext.trim().eq_ignore_ascii_case(&extension)
            })
            .map(|layout| layout.code.clone())
            .collect();
        if codes.is_empty() {
            continue;
        }
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                issues.push(Issue {
                    path,
                    kind: IssueKind::Read(error.to_string()),
                });
                continue;
            }
        };
        let Some(text) = decode(&bytes, encoding) else {
            issues.push(Issue {
                path,
                kind: IssueKind::InvalidEncoding,
            });
            continue;
        };
        let content = if is_lesson {
            let lessons = parse_lessons(&text);
            if lessons.is_empty() {
                issues.push(Issue {
                    path,
                    kind: IssueKind::InvalidLessons,
                });
                continue;
            }
            Content::Lessons(lessons)
        } else {
            Content::Phrases(parse_phrases(&text))
        };
        files.push(ContentFile {
            path,
            extension,
            layouts: codes,
            content,
        });
    }
    Ok(Preview {
        layouts,
        files,
        issues,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn fixture() -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "stamina-preview-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(path.join("Data")).unwrap();
        fs::write(
            path.join("Layouts.ini"),
            b"[LAYOUTS]\r\n00000409=en,us,English,abc\r\n00000419=ru,ru,Russian,abc\r\n",
        )
        .unwrap();
        path
    }

    #[test]
    fn previews_layouts_lessons_and_phrases_without_touching_sources() {
        let root = fixture();
        let lesson = b"[#] First\r\nabc\r\n";
        let phrase = "Привет!\r\n";
        let (cp, _, _) = encoding_rs::WINDOWS_1251.encode(phrase);
        fs::write(root.join("Data/lessons.us"), lesson).unwrap();
        fs::write(root.join("Data/phrases.ru"), &cp).unwrap();
        fs::write(root.join("Data/random.ru"), b"ignored").unwrap();
        fs::write(root.join("Data/lessons.bak"), b"not a lesson").unwrap();
        fs::write(root.join("Data/phrases.zip"), [0x98]).unwrap();
        fs::create_dir(root.join("Data/lessons.not-a-file")).unwrap();
        let result = inspect(&root, Encoding::Windows1251).unwrap();
        assert_eq!(result.files.len(), 2);
        assert!(result.issues.is_empty());
        assert_eq!(result.files[0].layouts, ["00000409"]);
        assert_eq!(result.files[1].layouts, ["00000419"]);
        assert!(
            matches!(&result.files[0].content, Content::Lessons(entries) if entries[0].name == "First" && entries[0].text.as_deref() == Some("abc"))
        );
        assert!(
            matches!(&result.files[1].content, Content::Phrases(phrases) if phrases.raw == phrase)
        );
        assert_eq!(fs::read(root.join("Data/lessons.us")).unwrap(), lesson);
        assert_eq!(fs::read(root.join("Data/phrases.ru")).unwrap(), cp.as_ref());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reports_bad_files_and_requires_explicit_valid_encoding() {
        let root = fixture();
        fs::write(root.join("Data/lessons.us"), b"not a lesson").unwrap();
        fs::write(root.join("Data/phrases.ru"), [0xff]).unwrap();
        let result = inspect(&root, Encoding::Utf8).unwrap();
        assert!(result.files.is_empty());
        assert_eq!(
            result.issues.iter().map(|i| &i.kind).collect::<Vec<_>>(),
            [&IssueKind::InvalidLessons, &IssueKind::InvalidEncoding]
        );
        assert_eq!(decode(&[0x98], Encoding::Windows1251), None);
        assert_eq!(
            decode(b"\xef\xbb\xbfhello", Encoding::Utf8).as_deref(),
            Some("hello")
        );
        fs::write(root.join("Layouts.ini"), b"broken").unwrap();
        assert!(matches!(
            inspect(&root, Encoding::Utf8),
            Err(PreviewError::InvalidLayouts { .. })
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_data_directory_is_reported() {
        let root = fixture();
        fs::remove_dir(root.join("Data")).unwrap();
        match inspect(&root, Encoding::Utf8) {
            Err(PreviewError::Read { path, source }) => {
                assert_eq!(path, root.join("Data"));
                assert_eq!(source.kind(), io::ErrorKind::NotFound);
            }
            other => panic!("unexpected result: {other:?}"),
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reports_missing_or_undecodable_layout_file() {
        let root = fixture();
        fs::remove_file(root.join("Layouts.ini")).unwrap();
        assert!(
            matches!(inspect(&root, Encoding::Utf8), Err(PreviewError::Read { source, .. }) if source.kind() == io::ErrorKind::NotFound)
        );
        fs::write(root.join("Layouts.ini"), [0xff]).unwrap();
        assert!(matches!(
            inspect(&root, Encoding::Utf8),
            Err(PreviewError::InvalidEncoding { .. })
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn skips_unrecognized_files_and_reports_invalid_matching_content() {
        let root = fixture();
        fs::write(root.join("Data/no-extension"), b"ignored").unwrap();
        fs::write(root.join("Data/other.us"), b"ignored").unwrap();
        fs::write(root.join("Data/lessons."), b"ignored").unwrap();
        fs::write(root.join("Data/lessons.us"), [0xff]).unwrap();
        fs::write(root.join("Data/phrases.ru"), b"").unwrap();
        let result = inspect(&root, Encoding::Utf8).unwrap();
        assert_eq!(result.files.len(), 1);
        assert!(matches!(&result.files[0].content, Content::Phrases(p) if p.raw.is_empty()));
        assert_eq!(
            result.issues,
            [Issue {
                path: root.join("Data/lessons.us"),
                kind: IssueKind::InvalidEncoding
            }]
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn formats_preview_failures_with_the_source_path() {
        let path = PathBuf::from("Layouts.ini");
        assert!(PreviewError::Read {
            path: path.clone(),
            source: io::Error::new(io::ErrorKind::NotFound, "missing"),
        }
        .to_string()
        .starts_with("Layouts.ini: missing"));
        assert_eq!(
            PreviewError::InvalidEncoding { path: path.clone() }.to_string(),
            "invalid encoding: Layouts.ini"
        );
        assert_eq!(
            PreviewError::InvalidLayouts { path }.to_string(),
            "no valid layouts: Layouts.ini"
        );
    }

    #[test]
    fn decodes_windows_1251_and_rejects_malformed_utf8() {
        assert_eq!(
            decode(&[0xcf, 0xf0, 0xe8, 0xe2, 0xe5, 0xf2], Encoding::Windows1251).as_deref(),
            Some("Привет")
        );
        assert_eq!(decode(&[0xc3, 0x28], Encoding::Utf8), None);
    }
}
