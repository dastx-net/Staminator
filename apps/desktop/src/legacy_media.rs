//! Read-only inspection and atomic copying of media from a Stamina installation.
use crate::legacy_hash;
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const MAX_AUDIO: u64 = 128 * 1024 * 1024;
const MAX_IMAGE: u64 = 32 * 1024 * 1024;
const MAX_ENTRIES: usize = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Music,
    ErrorSound,
    StartSound,
    GoodSound,
    BadSound,
    LaughSound,
    HelloSound,
    ByeSound,
    Background,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaItem {
    pub source: PathBuf,
    pub kind: MediaKind,
    pub size: u64,
    digest: String,
}

impl MediaItem {
    /// BMP backgrounds are converted to PNG; other filenames remain unchanged.
    pub fn destination_name(&self) -> std::ffi::OsString {
        let name = self.source.file_name().unwrap_or_default();
        if self.kind == MediaKind::Background
            && self
                .source
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("bmp"))
        {
            let mut name = Path::new(name)
                .file_stem()
                .unwrap_or_default()
                .to_os_string();
            name.push(".png");
            name
        } else {
            name.to_os_string()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaIssue {
    pub path: PathBuf,
    pub reason: MediaIssueReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaIssueReason {
    Read,
    Invalid,
    Unsupported,
    SymbolicLink,
    NotDirectory,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaPreview {
    pub files: Vec<MediaItem>,
    pub issues: Vec<MediaIssue>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conflict {
    Skip,
    Copy,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportOutcome {
    Imported(PathBuf),
    Skipped,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Junctions and other reparse points must not redirect traversal.
        metadata.file_type().is_symlink() || metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn max_size(kind: MediaKind) -> u64 {
    match kind {
        MediaKind::Background => MAX_IMAGE,
        _ => MAX_AUDIO,
    }
}

fn supported(path: &Path, kind: MediaKind) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    match kind {
        MediaKind::Background => ["jpg", "jpeg", "png", "bmp"]
            .iter()
            .any(|v| ext.eq_ignore_ascii_case(v)),
        _ => ["wav", "mp3"].iter().any(|v| ext.eq_ignore_ascii_case(v)),
    }
}

fn decode_image(bytes: &[u8], path: &Path) -> io::Result<image::DynamicImage> {
    let mut reader = image::ImageReader::new(io::Cursor::new(bytes)).with_guessed_format()?;
    let format = reader.format();
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    let matches = (ext.eq_ignore_ascii_case("png") && format == Some(image::ImageFormat::Png))
        || (["jpg", "jpeg"].iter().any(|v| ext.eq_ignore_ascii_case(v))
            && format == Some(image::ImageFormat::Jpeg))
        || (ext.eq_ignore_ascii_case("bmp") && format == Some(image::ImageFormat::Bmp));
    if !matches {
        return Err(invalid("image format does not match extension"));
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    reader
        .decode()
        .map_err(|_| invalid("invalid or unsupported image"))
}

fn read_checked(path: &Path, kind: MediaKind) -> io::Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() || is_link(&meta) {
        return Err(invalid("not a regular file"));
    }
    if meta.len() == 0 || meta.len() > max_size(kind) {
        return Err(invalid("unsupported file size"));
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(max_size(kind) + 1)
        .read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() as u64 > max_size(kind) {
        return Err(invalid("unsupported file size"));
    }
    match kind {
        MediaKind::Background => {
            decode_image(&bytes, path)?;
        }
        _ => {
            let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
            let wav = bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE");
            let mp3 = bytes.starts_with(b"ID3")
                || bytes
                    .windows(2)
                    .take(4096)
                    .any(|p| p[0] == 0xff && p[1] & 0xe0 == 0xe0);
            if (ext.eq_ignore_ascii_case("wav") && !wav)
                || (ext.eq_ignore_ascii_case("mp3") && !mp3)
            {
                return Err(invalid("audio format does not match extension"));
            }
            rodio::Decoder::try_from(io::Cursor::new(bytes.clone()))
                .map_err(|_| invalid("invalid or unsupported audio"))?;
        }
    }
    Ok(bytes)
}

/// Inspect the four top-level resource folders. Unsupported names and links are reported.
#[cfg(test)]
pub fn inspect(root: &Path) -> io::Result<MediaPreview> {
    inspect_impl(root, None)
}

/// Stop a background scan between files when the preview is discarded.
pub fn inspect_cancellable(
    root: &Path,
    cancelled: &std::sync::atomic::AtomicBool,
) -> io::Result<MediaPreview> {
    inspect_impl(root, Some(cancelled))
}

fn inspect_impl(
    root: &Path,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
) -> io::Result<MediaPreview> {
    let root = root.canonicalize()?;
    if !root.is_dir() {
        return Err(invalid("source is not a directory"));
    }
    let mut out = MediaPreview::default();
    let mut count = 0usize;
    for (folder, kind) in [
        ("Music", MediaKind::Music),
        ("Sound", MediaKind::ErrorSound),
        ("Skins", MediaKind::Background),
    ] {
        if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "media scan cancelled",
            ));
        }
        let directory = root.join(folder);
        let meta = match fs::symlink_metadata(&directory) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                out.issues.push(MediaIssue {
                    path: directory,
                    reason: MediaIssueReason::Read,
                });
                continue;
            }
        };
        if !meta.is_dir() || is_link(&meta) {
            out.issues.push(MediaIssue {
                path: directory,
                reason: MediaIssueReason::NotDirectory,
            });
            continue;
        }
        let resolved_dir = match directory.canonicalize() {
            Ok(path) if path.starts_with(&root) => path,
            Ok(_) => {
                out.issues.push(MediaIssue {
                    path: directory,
                    reason: MediaIssueReason::SymbolicLink,
                });
                continue;
            }
            Err(_) => {
                out.issues.push(MediaIssue {
                    path: directory,
                    reason: MediaIssueReason::Read,
                });
                continue;
            }
        };
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(_) => {
                out.issues.push(MediaIssue {
                    path: directory,
                    reason: MediaIssueReason::Read,
                });
                continue;
            }
        };
        for entry in entries {
            if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "media scan cancelled",
                ));
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    out.issues.push(MediaIssue {
                        path: directory.clone(),
                        reason: MediaIssueReason::Read,
                    });
                    continue;
                }
            };
            count += 1;
            if count > MAX_ENTRIES {
                return Err(invalid("too many source entries"));
            }
            let path = entry.path();
            let ty = match entry.file_type() {
                Ok(ty) => ty,
                Err(_) => {
                    out.issues.push(MediaIssue {
                        path,
                        reason: MediaIssueReason::Read,
                    });
                    continue;
                }
            };
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(_) => {
                    out.issues.push(MediaIssue {
                        path,
                        reason: MediaIssueReason::Read,
                    });
                    continue;
                }
            };
            if is_link(&metadata) {
                out.issues.push(MediaIssue {
                    path,
                    reason: MediaIssueReason::SymbolicLink,
                });
                continue;
            }
            if !ty.is_file() {
                continue;
            }
            match path.canonicalize() {
                Ok(resolved) if resolved.parent() == Some(resolved_dir.as_path()) => {}
                Ok(_) => {
                    out.issues.push(MediaIssue {
                        path,
                        reason: MediaIssueReason::SymbolicLink,
                    });
                    continue;
                }
                Err(_) => {
                    out.issues.push(MediaIssue {
                        path,
                        reason: MediaIssueReason::Read,
                    });
                    continue;
                }
            }
            let kind = if kind == MediaKind::ErrorSound {
                let Some(kind) = sound_kind(&entry.file_name().to_string_lossy()) else {
                    continue;
                };
                kind
            } else {
                kind
            };
            if !supported(&path, kind) {
                out.issues.push(MediaIssue {
                    path,
                    reason: MediaIssueReason::Unsupported,
                });
                continue;
            }
            match read_checked(&path, kind) {
                Ok(bytes) => out.files.push(MediaItem {
                    source: path,
                    kind,
                    size: bytes.len() as u64,
                    digest: legacy_hash::digest(&[&bytes]),
                }),
                Err(error) => out.issues.push(MediaIssue {
                    path,
                    reason: if error.kind() == io::ErrorKind::InvalidData {
                        MediaIssueReason::Invalid
                    } else {
                        MediaIssueReason::Read
                    },
                }),
            }
        }
    }
    out.files.sort_by(|a, b| a.source.cmp(&b.source));
    out.issues.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn sound_kind(name: &str) -> Option<MediaKind> {
    let name = name.to_ascii_lowercase();
    [
        ("ow", MediaKind::ErrorSound),
        ("start", MediaKind::StartSound),
        ("good", MediaKind::GoodSound),
        ("bad", MediaKind::BadSound),
        ("laugh", MediaKind::LaughSound),
        ("hello", MediaKind::HelloSound),
        ("bye", MediaKind::ByeSound),
    ]
    .into_iter()
    .find_map(|(prefix, kind)| name.starts_with(prefix).then_some(kind))
}

fn source_folder(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Music => "Music",
        MediaKind::ErrorSound
        | MediaKind::StartSound
        | MediaKind::GoodSound
        | MediaKind::BadSound
        | MediaKind::LaughSound
        | MediaKind::HelloSound
        | MediaKind::ByeSound => "Sound",
        MediaKind::Background => "Skins",
    }
}

/// Reject destinations resolving inside the source installation before any save.
pub fn check_destinations(root: &Path, destinations: &[&Path]) -> io::Result<()> {
    use std::path::Component;
    let root = root.canonicalize()?;
    for destination in destinations {
        if !destination.is_absolute()
            || destination
                .components()
                .any(|c| matches!(c, Component::ParentDir))
        {
            return Err(invalid("invalid destination"));
        }
        let mut parent = *destination;
        while !parent.exists() {
            parent = parent
                .parent()
                .ok_or_else(|| invalid("invalid destination"))?;
        }
        if parent.canonicalize()?.starts_with(&root) {
            return Err(invalid("destination is inside source"));
        }
    }
    Ok(())
}

/// Publish one file as a distinct atomic portion; neither existing files nor source are modified.
pub fn import(
    root: &Path,
    item: &MediaItem,
    destination_dir: &Path,
    conflict: Conflict,
) -> io::Result<ImportOutcome> {
    let root = root.canonicalize()?;
    let source_dir = root.join(source_folder(item.kind));
    let meta = fs::symlink_metadata(&source_dir)?;
    if !meta.is_dir() || is_link(&meta) {
        return Err(invalid("source directory is not regular"));
    }
    let expected_parent = source_dir.canonicalize()?;
    if !expected_parent.starts_with(&root) {
        return Err(invalid("source directory is outside installation"));
    }
    let path = item.source.canonicalize()?;
    if path.parent() != Some(expected_parent.as_path()) || !supported(&path, item.kind) {
        return Err(invalid("source is outside its resource folder"));
    }
    let filename = item
        .source
        .file_name()
        .ok_or_else(|| invalid("missing filename"))?
        .to_string_lossy()
        .to_ascii_lowercase();
    if source_folder(item.kind) == "Sound" && sound_kind(&filename) != Some(item.kind) {
        return Err(invalid("source category changed"));
    }
    let bytes = read_checked(&item.source, item.kind)?;
    if bytes.len() as u64 != item.size || legacy_hash::digest(&[&bytes]) != item.digest {
        return Err(invalid("source file changed after inspection"));
    }
    check_destinations(&root, &[destination_dir])?;
    fs::create_dir_all(destination_dir)?;
    let target_dir = destination_dir.canonicalize()?;
    if target_dir.starts_with(&root) {
        return Err(invalid("destination is inside source"));
    }
    let name = item
        .source
        .file_name()
        .ok_or_else(|| invalid("missing filename"))?;
    let stem = Path::new(name)
        .file_stem()
        .ok_or_else(|| invalid("invalid filename"))?;
    let source_extension = Path::new(name)
        .extension()
        .ok_or_else(|| invalid("missing extension"))?;
    let bmp = item.kind == MediaKind::Background && source_extension.eq_ignore_ascii_case("bmp");
    let extension = if bmp {
        std::ffi::OsStr::new("png")
    } else {
        source_extension
    };
    let bytes = if bmp {
        let decoded = decode_image(&bytes, &item.source)?;
        let mut encoded = io::Cursor::new(Vec::new());
        decoded
            .write_to(&mut encoded, image::ImageFormat::Png)
            .map_err(|_| invalid("failed to convert BMP"))?;
        let encoded = encoded.into_inner();
        if encoded.len() as u64 > MAX_IMAGE {
            return Err(invalid("converted image exceeds size limit"));
        }
        encoded
    } else {
        bytes
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let (temp, mut file) = loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let temp = target_dir.join(format!(".stamina-import-{}-{id}.tmp", std::process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
        {
            Ok(file) => break (temp, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let result = (|| {
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        for suffix in 1u32..=10_000 {
            let name = if suffix == 1 && !bmp {
                name.to_os_string()
            } else if suffix == 1 {
                let mut name = stem.to_os_string();
                name.push(".png");
                name
            } else {
                let mut name = stem.to_os_string();
                name.push(format!(" ({suffix})."));
                name.push(extension);
                name
            };
            let target = target_dir.join(name);
            match fs::hard_link(&temp, &target) {
                Ok(()) => return Ok(ImportOutcome::Imported(target)),
                Err(error)
                    if error.kind() == io::ErrorKind::AlreadyExists
                        && conflict == Conflict::Skip =>
                {
                    return Ok(ImportOutcome::Skipped);
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "too many name conflicts",
        ))
    })();
    let _ = fs::remove_file(&temp);
    result
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchImportError {
    pub kind: io::ErrorKind,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchImportEntry {
    pub source: PathBuf,
    pub kind: MediaKind,
    pub outcome: Result<ImportOutcome, BatchImportError>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BatchImportReport {
    pub entries: Vec<BatchImportEntry>,
    pub cancelled: bool,
}

/// Import each selected resource as a separate atomic operation. Cancellation is checked
/// between files so completed outcomes remain available to the caller.
pub fn import_batch_cancellable(
    root: &Path,
    files: &[(MediaItem, PathBuf)],
    conflict: Conflict,
    cancelled: &std::sync::atomic::AtomicBool,
) -> BatchImportReport {
    run_import_batch(files, cancelled, |item, destination| {
        import(root, item, destination, conflict)
    })
}

fn run_import_batch(
    files: &[(MediaItem, PathBuf)],
    cancelled: &std::sync::atomic::AtomicBool,
    mut import_one: impl FnMut(&MediaItem, &Path) -> io::Result<ImportOutcome>,
) -> BatchImportReport {
    let mut report = BatchImportReport::default();
    for (index, (item, destination)) in files.iter().enumerate() {
        if cancelled.load(Ordering::Relaxed) {
            report.cancelled = index < files.len();
            break;
        }
        report.entries.push(BatchImportEntry {
            source: item.source.clone(),
            kind: item.kind,
            outcome: import_one(item, destination).map_err(|error| BatchImportError {
                kind: error.kind(),
                message: error.to_string(),
            }),
        });
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "staminator-media-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        for name in ["Music", "Menu", "Sound", "Skins"] {
            fs::create_dir_all(path.join("source").join(name)).unwrap();
        }
        path
    }

    fn wav() -> Vec<u8> {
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
    fn imports_and_decodes_microsoft_adpcm_wav() {
        let root = fixture();
        let source = root.join("source");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&78u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&50u32.to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&8000u32.to_le_bytes());
        bytes.extend_from_slice(&16000u32.to_le_bytes());
        bytes.extend_from_slice(&8u16.to_le_bytes());
        bytes.extend_from_slice(&4u16.to_le_bytes());
        bytes.extend_from_slice(&32u16.to_le_bytes());
        bytes.extend_from_slice(&4u16.to_le_bytes());
        bytes.extend_from_slice(&7u16.to_le_bytes());
        for coefficient in [
            256i16, 0, 512, -256, 0, 0, 192, 64, 240, 0, 460, -208, 392, -232,
        ] {
            bytes.extend_from_slice(&coefficient.to_le_bytes());
        }
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&8u32.to_le_bytes());
        bytes.extend_from_slice(&[0, 16, 0, 0, 0, 0, 0, 0]);
        fs::write(source.join("Sound/Ow-adpcm.wav"), &bytes).unwrap();
        let preview = inspect(&source).unwrap();
        assert!(preview.issues.is_empty());
        let destination = root.join("app/Sound");
        let ImportOutcome::Imported(path) =
            import(&source, &preview.files[0], &destination, Conflict::Skip).unwrap()
        else {
            panic!("expected imported audio");
        };
        let decoded = rodio::Decoder::try_from(io::Cursor::new(fs::read(path).unwrap())).unwrap();
        assert!(decoded.count() >= 4);
        fs::remove_dir_all(root).unwrap();
    }

    fn image_bytes(format: image::ImageFormat) -> Vec<u8> {
        let image = image::DynamicImage::new_rgb8(2, 2);
        let mut output = io::Cursor::new(Vec::new());
        image.write_to(&mut output, format).unwrap();
        output.into_inner()
    }

    #[test]
    fn reports_corrupt_empty_and_mislabelled_resources_without_importing_them() {
        let root = fixture();
        let source = root.join("source");
        fs::write(source.join("Sound/Ow-empty.wav"), []).unwrap();
        fs::write(source.join("Sound/Start-fake.wav"), b"not an audio file").unwrap();
        fs::write(source.join("Music/broken.mp3"), b"ID3broken").unwrap();
        fs::write(
            source.join("Skins/wrong.jpg"),
            image_bytes(image::ImageFormat::Png),
        )
        .unwrap();
        fs::write(source.join("Skins/truncated.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        fs::write(source.join("Menu/unknown.ogg"), b"not supported").unwrap();
        let preview = inspect(&source).unwrap();
        assert!(preview.files.is_empty());
        assert_eq!(
            preview
                .issues
                .iter()
                .filter(|issue| issue.reason == MediaIssueReason::Invalid)
                .count(),
            5
        );
        assert!(
            preview
                .issues
                .iter()
                .all(|issue| issue.reason != MediaIssueReason::Unsupported)
        );
        assert!(!root.join("app").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancelled_preview_stops_without_changing_source() {
        let root = fixture();
        let source = root.join("source");
        let bytes = wav();
        let track = source.join("Music/song.wav");
        fs::write(&track, &bytes).unwrap();
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        assert_eq!(
            inspect_cancellable(&source, &cancelled).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(fs::read(&track).unwrap(), bytes);
        cancelled.store(false, Ordering::Relaxed);
        assert_eq!(
            inspect_cancellable(&source, &cancelled)
                .unwrap()
                .files
                .len(),
            1
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_invalid_source_and_destination_paths_without_writing() {
        let root = fixture();
        let source = root.join("source");
        fs::write(source.join("Music/song.wav"), wav()).unwrap();
        let item = inspect(&source).unwrap().files.remove(0);
        assert!(inspect(&source.join("Music/song.wav")).is_err());
        assert!(check_destinations(&source, &[Path::new("relative")]).is_err());
        assert!(check_destinations(&source, &[&root.join("app/../source")]).is_err());
        fs::remove_file(&item.source).unwrap();
        assert!(import(&source, &item, &root.join("app/Music"), Conflict::Skip).is_err());
        assert!(!root.join("app").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reports_resource_folder_that_is_a_file_and_keeps_other_folders_readable() {
        let root = fixture();
        let source = root.join("source");
        fs::remove_dir(source.join("Music")).unwrap();
        fs::write(source.join("Music"), b"not a directory").unwrap();
        fs::write(source.join("Sound/Ow1.wav"), wav()).unwrap();
        let preview = inspect(&source).unwrap();
        assert_eq!(preview.files.len(), 1);
        assert!(
            preview
                .issues
                .iter()
                .any(|issue| issue.path.ends_with("Music")
                    && issue.reason == MediaIssueReason::NotDirectory)
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_destination_creation_keeps_source_and_existing_file_unchanged() {
        let root = fixture();
        let source = root.join("source");
        let bytes = wav();
        fs::write(source.join("Music/song.wav"), &bytes).unwrap();
        let item = inspect(&source).unwrap().files.remove(0);
        let blocker = root.join("occupied");
        fs::write(&blocker, b"existing").unwrap();
        assert!(import(&source, &item, &blocker.join("Music"), Conflict::Copy).is_err());
        assert_eq!(fs::read(&blocker).unwrap(), b"existing");
        assert_eq!(fs::read(&item.source).unwrap(), bytes);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn batch_keeps_successful_copy_and_reports_changed_source() {
        let root = fixture();
        let source = root.join("source");
        fs::write(source.join("Music/first.wav"), wav()).unwrap();
        fs::write(source.join("Music/second.wav"), wav()).unwrap();
        let preview = inspect(&source).unwrap();
        let first = preview.files[0].clone();
        let second = preview.files[1].clone();
        let mut changed = wav();
        *changed.last_mut().unwrap() = 3;
        fs::write(&second.source, changed).unwrap();
        let dest = root.join("app/Music");
        let entries = vec![(first, dest.clone()), (second, dest.clone())];
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let report = import_batch_cancellable(&source, &entries, Conflict::Skip, &cancelled);
        assert!(!report.cancelled);
        assert!(matches!(
            report.entries[0].outcome,
            Ok(ImportOutcome::Imported(_))
        ));
        assert_eq!(
            report.entries[1].outcome.as_ref().unwrap_err().kind,
            io::ErrorKind::InvalidData
        );
        assert_eq!(fs::read_dir(dest).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn discovers_supported_resources_and_classifies_original_events() {
        let root = fixture();
        let source = root.join("source");
        for path in [
            "Music/song.wav",
            "Menu/Menu1.wav",
            "Sound/Ow1.wav",
            "Sound/Start1.wav",
            "Sound/Good1.wav",
            "Sound/Bad1.wav",
            "Sound/Laugh1.wav",
            "Sound/Hello1.wav",
            "Sound/Bye1.wav",
            "Sound/Unknown1.wav",
        ] {
            fs::write(source.join(path), wav()).unwrap();
        }
        fs::write(
            source.join("Skins/field.png"),
            image_bytes(image::ImageFormat::Png),
        )
        .unwrap();
        fs::write(
            source.join("Skins/field.bmp"),
            image_bytes(image::ImageFormat::Bmp),
        )
        .unwrap();
        fs::write(source.join("Skins/invalid.jpg"), b"bad").unwrap();
        fs::write(source.join("Music/unsupported.txt"), b"skip").unwrap();
        fs::create_dir(source.join("Skins/Keyboard")).unwrap();
        let preview = inspect(&source).unwrap();
        for kind in [
            MediaKind::Music,
            MediaKind::ErrorSound,
            MediaKind::StartSound,
            MediaKind::GoodSound,
            MediaKind::BadSound,
            MediaKind::LaughSound,
            MediaKind::HelloSound,
            MediaKind::ByeSound,
        ] {
            assert_eq!(preview.files.iter().filter(|f| f.kind == kind).count(), 1);
        }
        assert_eq!(
            preview
                .files
                .iter()
                .filter(|f| f.kind == MediaKind::Background)
                .count(),
            2
        );
        assert_eq!(preview.issues.len(), 2);
        assert!(preview.issues.iter().all(|i| !i.path.ends_with("Keyboard")));
        assert_eq!(
            preview
                .files
                .iter()
                .find(|f| f.source.ends_with("field.bmp"))
                .unwrap()
                .destination_name(),
            "field.png"
        );
        let mut tampered = preview
            .files
            .iter()
            .find(|f| f.kind == MediaKind::StartSound)
            .unwrap()
            .clone();
        tampered.kind = MediaKind::ErrorSound;
        assert!(import(&source, &tampered, &root.join("app/Sound"), Conflict::Skip).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn transfers_every_media_category_without_altering_sources() {
        let root = fixture();
        let source = root.join("source");
        for path in [
            "Music/song.wav",
            "Menu/Menu1.wav",
            "Sound/Ow1.wav",
            "Sound/Start1.wav",
            "Sound/Good1.wav",
            "Sound/Bad1.wav",
            "Sound/Laugh1.wav",
            "Sound/Hello1.wav",
            "Sound/Bye1.wav",
            "Sound/Unknown1.wav",
        ] {
            fs::write(source.join(path), wav()).unwrap();
        }
        fs::write(
            source.join("Skins/field.bmp"),
            image_bytes(image::ImageFormat::Bmp),
        )
        .unwrap();
        let preview = inspect(&source).unwrap();
        let before: Vec<_> = preview
            .files
            .iter()
            .map(|item| legacy_hash::digest(&[&fs::read(&item.source).unwrap()]))
            .collect();
        let destinations: Vec<_> = preview
            .files
            .iter()
            .map(|item| {
                let folder = match item.kind {
                    MediaKind::Music => "Music",
                    MediaKind::ErrorSound => "Sound",
                    MediaKind::StartSound => "Sound/Start",
                    MediaKind::GoodSound => "Sound/Good",
                    MediaKind::BadSound => "Sound/Bad",
                    MediaKind::LaughSound => "Sound/Laugh",
                    MediaKind::HelloSound => "Sound/Hello",
                    MediaKind::ByeSound => "Sound/Bye",
                    MediaKind::Background => "Backgrounds",
                };
                (item.clone(), root.join("app").join(folder))
            })
            .collect();
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let report = import_batch_cancellable(&source, &destinations, Conflict::Skip, &cancelled);
        assert!(!report.cancelled);
        assert_eq!(report.entries.len(), preview.files.len());
        assert!(
            report
                .entries
                .iter()
                .all(|entry| matches!(entry.outcome, Ok(ImportOutcome::Imported(_))))
        );
        for item in &preview.files {
            let dest = root.join("app").join(match item.kind {
                MediaKind::Music => "Music",
                MediaKind::ErrorSound => "Sound",
                MediaKind::StartSound => "Sound/Start",
                MediaKind::GoodSound => "Sound/Good",
                MediaKind::BadSound => "Sound/Bad",
                MediaKind::LaughSound => "Sound/Laugh",
                MediaKind::HelloSound => "Sound/Hello",
                MediaKind::ByeSound => "Sound/Bye",
                MediaKind::Background => "Backgrounds",
            });
            assert_eq!(
                import(&source, item, &dest, Conflict::Skip).unwrap(),
                ImportOutcome::Skipped
            );
            assert!(matches!(
                import(&source, item, &dest, Conflict::Copy).unwrap(),
                ImportOutcome::Imported(_)
            ));
            assert_eq!(
                fs::read_dir(dest)
                    .unwrap()
                    .filter_map(Result::ok)
                    .filter(|entry| entry.file_type().unwrap().is_file())
                    .count(),
                2
            );
        }
        assert!(root.join("app/Backgrounds/field.png").is_file());
        assert!(root.join("app/Sound/Start/Start1.wav").is_file());
        assert!(root.join("app/Sound/Good/Good1.wav").is_file());
        assert!(!root.join("app/Menu").exists());
        assert!(!root.join("app/Sound/Unassigned").exists());
        let after: Vec<_> = preview
            .files
            .iter()
            .map(|item| legacy_hash::digest(&[&fs::read(&item.source).unwrap()]))
            .collect();
        assert_eq!(before, after);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_linked_source_or_destination_when_platform_allows_links() {
        let root = fixture();
        let source = root.join("source");
        fs::write(source.join("Music/original.wav"), wav()).unwrap();
        let source_link = source.join("Music/linked.wav");
        let dest_link = root.join("dest-link");
        #[cfg(unix)]
        let links_created =
            std::os::unix::fs::symlink(source.join("Music/original.wav"), &source_link).is_ok()
                && std::os::unix::fs::symlink(&source, &dest_link).is_ok();
        #[cfg(windows)]
        let links_created =
            std::os::windows::fs::symlink_file(source.join("Music/original.wav"), &source_link)
                .is_ok()
                && std::os::windows::fs::symlink_dir(&source, &dest_link).is_ok();
        if links_created {
            let preview = inspect(&source).unwrap();
            assert_eq!(preview.files.len(), 1);
            assert!(
                preview
                    .issues
                    .iter()
                    .any(|issue| issue.reason == MediaIssueReason::SymbolicLink)
            );
            assert!(check_destinations(&source, &[&dest_link.join("new")]).is_err());
            assert!(
                import(
                    &source,
                    &preview.files[0],
                    &dest_link.join("new"),
                    Conflict::Copy
                )
                .is_err()
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn does_not_scan_a_linked_resource_directory() {
        let root = fixture();
        let source = root.join("source");
        let outside = root.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("Ow.wav"), wav()).unwrap();
        fs::remove_dir(source.join("Sound")).unwrap();
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, source.join("Sound")).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&outside, source.join("Sound")).is_ok();
        if linked {
            let preview = inspect(&source).unwrap();
            assert!(preview.files.is_empty());
            assert!(
                preview
                    .issues
                    .iter()
                    .any(|issue| issue.path.ends_with("Sound"))
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copies_atomically_with_conflict_choice_and_detects_changed_source() {
        let root = fixture();
        let source = root.join("source");
        let dest = root.join("app/Music");
        let bytes = wav();
        fs::write(source.join("Music/song.wav"), &bytes).unwrap();
        let preview = inspect(&source).unwrap();
        let item = &preview.files[0];
        assert!(matches!(
            import(&source, item, &dest, Conflict::Skip).unwrap(),
            ImportOutcome::Imported(_)
        ));
        assert_eq!(
            import(&source, item, &dest, Conflict::Skip).unwrap(),
            ImportOutcome::Skipped
        );
        assert!(matches!(
            import(&source, item, &dest, Conflict::Copy).unwrap(),
            ImportOutcome::Imported(_)
        ));
        assert_eq!(fs::read(dest.join("song.wav")).unwrap(), bytes);
        assert_eq!(fs::read(dest.join("song (2).wav")).unwrap(), bytes);
        let mut changed = wav();
        *changed.last_mut().unwrap() = 1;
        fs::write(&item.source, changed).unwrap();
        assert!(import(&source, item, &dest, Conflict::Copy).is_err());
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 2);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bmp_is_converted_without_touching_the_source_or_overwriting_existing_png() {
        let root = fixture();
        let source = root.join("source");
        let dest = root.join("app/Backgrounds");
        let bmp = image_bytes(image::ImageFormat::Bmp);
        let src = source.join("Skins/field.bmp");
        fs::write(&src, &bmp).unwrap();
        let item = inspect(&source).unwrap().files.remove(0);
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("field.png"), b"existing").unwrap();
        assert_eq!(
            import(&source, &item, &dest, Conflict::Skip).unwrap(),
            ImportOutcome::Skipped
        );
        assert!(matches!(
            import(&source, &item, &dest, Conflict::Copy).unwrap(),
            ImportOutcome::Imported(_)
        ));
        assert_eq!(fs::read(dest.join("field.png")).unwrap(), b"existing");
        assert_eq!(image::open(dest.join("field (2).png")).unwrap().width(), 2);
        assert_eq!(fs::read(src).unwrap(), bmp);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancelled_batch_keeps_completed_file_outcomes() {
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let item = |name: &str| MediaItem {
            source: PathBuf::from(name),
            kind: MediaKind::Music,
            size: 0,
            digest: String::new(),
        };
        let files = vec![
            (item("one.mp3"), PathBuf::from("music")),
            (item("two.mp3"), PathBuf::from("music")),
        ];
        let mut attempts = 0;
        let report = run_import_batch(&files, &cancelled, |item, _| {
            attempts += 1;
            cancelled.store(true, Ordering::Relaxed);
            Ok(ImportOutcome::Imported(PathBuf::from(
                item.source.file_name().unwrap(),
            )))
        });
        assert!(report.cancelled);
        assert_eq!(attempts, 1);
        assert_eq!(report.entries.len(), 1);
        assert_eq!(report.entries[0].source, PathBuf::from("one.mp3"));
        assert!(matches!(
            report.entries[0].outcome,
            Ok(ImportOutcome::Imported(_))
        ));
    }

    #[test]
    fn refuses_destination_inside_source_without_creating_directories() {
        let root = fixture();
        let source = root.join("source");
        fs::write(source.join("Music/song.wav"), wav()).unwrap();
        let item = inspect(&source).unwrap().files.remove(0);
        let nested = source.join("new/deep");
        assert!(check_destinations(&source, &[&nested]).is_err());
        assert!(import(&source, &item, &nested, Conflict::Copy).is_err());
        assert!(!source.join("new").exists());
        fs::remove_dir_all(root).unwrap();
    }
}
