//! Read-only inspection of legacy users and their per-layout progress.

use crate::{
    legacy_content::{decode, Encoding},
    progress::{parse_progress_detailed, ProgressRecord},
    Layout,
};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

/// A diagnostic never contains a training text or a malformed input line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IssueKind {
    Read(io::ErrorKind),
    InvalidEncoding,
    InvalidOptions,
    InvalidProgressLine(usize),
    UnsupportedProgress,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Issue {
    pub path: PathBuf,
    pub kind: IssueKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    /// Raw source bytes for determining whether a later import is a repeat.
    pub bytes: Vec<u8>,
    /// `[KEYB] Show`; absent or an unsupported value is not imported.
    pub show_keyboard: Option<bool>,
    /// `[SOUND] Music`; this does not control sound effects.
    pub music_enabled: Option<bool>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProgressFile {
    pub path: PathBuf,
    pub extension: String,
    /// All layout codes using this extension, not a guessed single layout.
    pub layouts: Vec<String>,
    /// The file is in original order, newest first.
    pub records: Vec<ProgressRecord>,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    pub name: String,
    pub path: PathBuf,
    pub options: Option<Options>,
    pub progress: Vec<ProgressFile>,
    pub issues: Vec<Issue>,
}

/// Inspect profiles without modifying the installation. Symbolic links are skipped.
pub fn inspect(root: &Path, layouts: &[Layout], encoding: Encoding) -> io::Result<Vec<Profile>> {
    let users_path = root.join("Users");
    let mut users = fs::read_dir(&users_path)?.collect::<Result<Vec<_>, _>>()?;
    users.sort_by_key(|entry| entry.file_name());
    let mut profiles = Vec::new();
    for user in users {
        let ty = user.file_type()?;
        if !ty.is_dir() || ty.is_symlink() {
            continue;
        }
        let Some(name) = user.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let path = user.path();
        let mut profile = Profile {
            name,
            path: path.clone(),
            options: None,
            progress: Vec::new(),
            issues: Vec::new(),
        };
        let entries = match fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(error) => {
                profile.issues.push(Issue {
                    path,
                    kind: IssueKind::Read(error.kind()),
                });
                profiles.push(profile);
                continue;
            }
        };
        let mut entries = entries.collect::<Result<Vec<_>, _>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let file_path = entry.path();
            let ty = match entry.file_type() {
                Ok(ty) => ty,
                Err(error) => {
                    profile.issues.push(Issue {
                        path: file_path,
                        kind: IssueKind::Read(error.kind()),
                    });
                    continue;
                }
            };
            if !ty.is_file() || ty.is_symlink() {
                continue;
            }
            let filename = entry.file_name();
            let Some(filename) = filename.to_str() else {
                continue;
            };
            let is_options = filename.eq_ignore_ascii_case("Options.ini");
            let extension = filename.split_once('.').and_then(|(prefix, ext)| {
                (prefix.eq_ignore_ascii_case("progress") && !ext.is_empty()).then_some(ext)
            });
            if !is_options && extension.is_none() {
                continue;
            }
            let codes: Vec<_> = extension
                .map(|ext| {
                    layouts
                        .iter()
                        .filter(|layout| layout.phrase_extension.trim().eq_ignore_ascii_case(ext))
                        .map(|layout| layout.code.clone())
                        .collect()
                })
                .unwrap_or_default();
            if extension.is_some() && codes.is_empty() {
                profile.issues.push(Issue {
                    path: file_path,
                    kind: IssueKind::UnsupportedProgress,
                });
                continue;
            }
            let bytes = match fs::read(&file_path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    profile.issues.push(Issue {
                        path: file_path,
                        kind: IssueKind::Read(error.kind()),
                    });
                    continue;
                }
            };
            let Some(text) = decode(&bytes, encoding) else {
                profile.issues.push(Issue {
                    path: file_path,
                    kind: IssueKind::InvalidEncoding,
                });
                continue;
            };
            if is_options {
                match parse_options(&text) {
                    Some((show_keyboard, music_enabled)) => {
                        profile.options = Some(Options {
                            bytes,
                            show_keyboard,
                            music_enabled,
                        })
                    }
                    None => profile.issues.push(Issue {
                        path: file_path,
                        kind: IssueKind::InvalidOptions,
                    }),
                }
            } else if let Some(extension) = extension {
                let parsed = parse_progress_detailed(&text);
                for diagnostic in parsed.diagnostics {
                    profile.issues.push(Issue {
                        path: file_path.clone(),
                        kind: IssueKind::InvalidProgressLine(diagnostic.line),
                    });
                }
                profile.progress.push(ProgressFile {
                    path: file_path,
                    extension: extension.to_owned(),
                    layouts: codes,
                    records: parsed.records,
                    bytes,
                });
            }
        }
        profiles.push(profile);
    }
    Ok(profiles)
}

/// Reject malformed INI rather than silently using values from a damaged file.
fn parse_options(text: &str) -> Option<(Option<bool>, Option<bool>)> {
    let mut section = "";
    let mut show = None;
    let mut music = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            section = line.strip_prefix('[')?.strip_suffix(']')?.trim();
            if section.is_empty() {
                return None;
            }
        } else {
            let (key, value) = line.split_once('=')?;
            if section.is_empty() || key.trim().is_empty() {
                return None;
            }
            if section.eq_ignore_ascii_case("KEYB") && key.trim().eq_ignore_ascii_case("Show") {
                show = match value.trim() {
                    "0" => Some(false),
                    "1" => Some(true),
                    _ => return None,
                };
            }
            if section.eq_ignore_ascii_case("SOUND") && key.trim().eq_ignore_ascii_case("Music") {
                music = match value.trim() {
                    "0" => Some(false),
                    "1" => Some(true),
                    _ => return None,
                };
            }
        }
    }
    Some((show, music))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_layouts;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn fixture() -> PathBuf {
        static ID: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "stamina-profiles-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("Users/Alice")).unwrap();
        root
    }

    fn layouts() -> Vec<Layout> {
        parse_layouts("[LAYOUTS]\n00000409=en,us,English,abc\n00000419=ru,ru,Russian,абв\n00010409=en,us,English 2,abc\n")
    }

    #[test]
    fn reads_profiles_and_original_metrics_without_changing_sources() {
        let root = fixture();
        let options = b"[GENERAL]\r\nLayout=1\r\n[KEYB]\r\nShow=0\r\n";
        let en = b"25.12.2024\t120\t1.50\t2:05\r\n24.12.2024\t90\t0.00\t1:30\r\n";
        let ru = b"01.01.2023\t130\t2.00\t3:05\r\n";
        fs::write(root.join("Users/Alice/Options.ini"), options).unwrap();
        fs::write(root.join("Users/Alice/progress.en"), en).unwrap();
        fs::write(root.join("Users/Alice/progress.ru"), ru).unwrap();
        fs::write(root.join("Users/Alice/random.en"), b"ignored").unwrap();
        let profiles = inspect(&root, &layouts(), Encoding::Windows1251).unwrap();
        assert_eq!(profiles.len(), 1);
        let p = &profiles[0];
        assert_eq!(p.name, "Alice");
        assert_eq!(p.options.as_ref().unwrap().show_keyboard, Some(false));
        assert!(p.issues.is_empty());
        assert_eq!(p.progress[0].layouts, ["00000409", "00010409"]);
        assert_eq!(p.progress[0].records[0].day, 25);
        assert_eq!(p.progress[0].records[0].speed, 120);
        assert_eq!(p.progress[0].records[0].errors, 1.5);
        assert_eq!(p.progress[0].records[0].minutes, 2);
        assert_eq!(p.progress[0].records[1].day, 24);
        assert_eq!(p.progress[1].layouts, ["00000419"]);
        assert_eq!(
            fs::read(root.join("Users/Alice/Options.ini")).unwrap(),
            options
        );
        assert_eq!(fs::read(root.join("Users/Alice/progress.en")).unwrap(), en);
        drop(profiles);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn diagnoses_bad_options_lines_and_encoding_without_exposing_contents() {
        let root = fixture();
        fs::write(root.join("Users/Alice/Options.ini"), b"[KEYB\nShow=1\n").unwrap();
        fs::write(
            root.join("Users/Alice/progress.en"),
            b"bad personal data\n01.01.2024 10 1.2 1:02\n",
        )
        .unwrap();
        fs::write(root.join("Users/Alice/progress.ru"), [0xff]).unwrap();
        fs::write(root.join("Users/Alice/progress.xyz"), b"ignored").unwrap();
        let profiles = inspect(&root, &layouts(), Encoding::Utf8).unwrap();
        let p = &profiles[0];
        assert!(p.options.is_none());
        assert_eq!(p.progress.len(), 1);
        assert_eq!(p.progress[0].records.len(), 1);
        assert!(p.issues.iter().any(|i| i.kind == IssueKind::InvalidOptions));
        assert!(p
            .issues
            .iter()
            .any(|i| i.kind == IssueKind::InvalidProgressLine(1)));
        assert!(p
            .issues
            .iter()
            .any(|i| i.kind == IssueKind::InvalidEncoding));
        assert!(p
            .issues
            .iter()
            .any(|i| i.kind == IssueKind::UnsupportedProgress));
        assert!(!format!("{:?}", p.issues).contains("personal data"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn absent_users_is_an_error_and_missing_options_are_allowed() {
        let root = fixture();
        let profiles = inspect(&root, &layouts(), Encoding::Utf8).unwrap();
        assert!(profiles[0].options.is_none());
        assert!(profiles[0].progress.is_empty());
        assert_eq!(
            inspect(&root.join("missing"), &layouts(), Encoding::Utf8)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn options_read_only_the_music_switch_from_sound_section() {
        assert_eq!(
            parse_options("[SOUND]\nMusic=0\nFunnyKeys=1\n"),
            Some((None, Some(false)))
        );
        assert_eq!(
            parse_options("[sound]\nmusic=1\n"),
            Some((None, Some(true)))
        );
        assert_eq!(
            parse_options("[GENERAL]\nMusic=1\n[SOUND]\nFunnyKeys=1\n"),
            Some((None, None))
        );
        assert_eq!(parse_options("[SOUND]\nMusic=2\n"), None);
        assert_eq!(parse_options("[SOUND]\nMusic=true\n"), None);
    }

    #[test]
    fn rejects_malformed_options_without_importing_partial_values() {
        for text in [
            "[]\n",
            "[KEYB\nShow=1\n",
            "[KEYB]\nShow=1\n[broken\n",
            "Show=1\n",
            "[KEYB]\n=1\n",
            "[KEYB]\nShow=yes\n",
            "[SOUND]\nMusic=3\n",
        ] {
            assert_eq!(parse_options(text), None, "accepted {text:?}");
        }
        assert_eq!(
            parse_options("; comment\n# comment\n[OTHER]\nArbitrary=value\n"),
            Some((None, None))
        );
    }

    #[test]
    fn ignores_directories_and_unrelated_profile_files() {
        let root = fixture();
        fs::create_dir(root.join("Users/Alice/progress.en")).unwrap();
        fs::write(root.join("Users/Alice/readme.txt"), b"ignored").unwrap();
        fs::write(root.join("Users/Alice/progress."), b"ignored").unwrap();
        fs::write(root.join("Users/Alice/progress.xyz"), b"unsupported").unwrap();
        let profiles = inspect(&root, &layouts(), Encoding::Utf8).unwrap();
        assert_eq!(profiles.len(), 1);
        assert!(profiles[0].options.is_none());
        assert!(profiles[0].progress.is_empty());
        assert_eq!(profiles[0].issues.len(), 1);
        assert_eq!(profiles[0].issues[0].kind, IssueKind::UnsupportedProgress);
        fs::remove_dir_all(root).unwrap();
    }
}
