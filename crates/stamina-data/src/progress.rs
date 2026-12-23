//! Reader for the per-layout progress files written by the original Stamina.
use crate::{decode_legacy, DataError};
use std::{fs, path::Path};

/// One row from an original Stamina progress file.
#[derive(Clone, Debug, PartialEq)]
pub struct ProgressRecord {
    pub day: u32,
    pub month: u32,
    pub year: u32,
    pub speed: u32,
    /// Error percentage as stored by the original program.
    pub errors: f32,
    pub minutes: u32,
    pub seconds: u32,
}

/// A row that could not be represented as an original Stamina result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgressDiagnostic {
    pub line: usize,
    pub text: String,
}

/// Parsed rows and line numbers for malformed rows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProgressParse {
    pub records: Vec<ProgressRecord>,
    pub diagnostics: Vec<ProgressDiagnostic>,
}

/// Parse rows accepted by `CProgress` in `Progress.cpp`. Malformed rows are skipped,
/// matching its behavior of adding a result only when all seven fields scan.
pub fn parse_progress(input: &str) -> Vec<ProgressRecord> {
    parse_progress_detailed(input).records
}

/// Parse rows while retaining diagnostics for malformed input.
pub fn parse_progress_detailed(input: &str) -> ProgressParse {
    let mut parsed = ProgressParse::default();
    for (index, line) in input.lines().enumerate() {
        match parse_line(line) {
            Some(record) => parsed.records.push(record),
            None if !line.trim().is_empty() => parsed.diagnostics.push(ProgressDiagnostic {
                line: index + 1,
                text: line.to_owned(),
            }),
            None => {}
        }
    }
    parsed
}

/// Read a progress file, decoding UTF-8 or the original Windows-1251 encoding.
pub fn read_progress(path: impl AsRef<Path>) -> Result<Vec<ProgressRecord>, DataError> {
    let path = path.as_ref();
    let bytes = fs::read(path).map_err(|source| DataError::Io {
        path: path.display().to_string(),
        source,
    })?;
    Ok(parse_progress(&decode_legacy(&bytes)))
}

fn parse_line(line: &str) -> Option<ProgressRecord> {
    let mut fields = line.split_whitespace();
    let date = fields.next()?;
    let speed = fields.next()?.parse::<u32>().ok()?;
    let errors = fields.next()?.parse::<f32>().ok()?;
    let duration = fields.next()?;
    let (day, month, year) = parse_date(date)?;
    let (minutes, seconds) = parse_duration(duration)?;
    if speed > u16::MAX as u32
        || !errors.is_finite()
        || errors < 0.0
        || minutes > u16::MAX as u32
        || seconds > u16::MAX as u32
    {
        return None;
    }
    Some(ProgressRecord {
        day,
        month,
        year,
        speed,
        errors,
        minutes,
        seconds,
    })
}

fn parse_date(value: &str) -> Option<(u32, u32, u32)> {
    let mut parts = value.split('.');
    let date = (
        parts.next()?.parse::<u32>().ok()?,
        parts.next()?.parse::<u32>().ok()?,
        parts.next()?.parse::<u32>().ok()?,
    );
    (parts.next().is_none()
        && date.0 <= u8::MAX as u32
        && date.1 <= u8::MAX as u32
        && date.2 <= u16::MAX as u32)
        .then_some(date)
}

fn parse_duration(value: &str) -> Option<(u32, u32)> {
    let (minutes, seconds) = value.split_once(':')?;
    if seconds.contains(':') {
        return None;
    }
    Some((minutes.parse().ok()?, seconds.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "stamina-progress-{name}-{}-{nonce}.dat",
            std::process::id()
        ))
    }

    #[test]
    fn parses_tabbed_rows_and_ignores_bad_rows() {
        let rows =
            parse_progress("23.11.1978\t123\t1.30\t5:05\r\ninvalid\n24.11.1978\t98\t0\t0:42\n");
        assert_eq!(
            rows,
            vec![
                ProgressRecord {
                    day: 23,
                    month: 11,
                    year: 1978,
                    speed: 123,
                    errors: 1.3,
                    minutes: 5,
                    seconds: 5
                },
                ProgressRecord {
                    day: 24,
                    month: 11,
                    year: 1978,
                    speed: 98,
                    errors: 0.0,
                    minutes: 0,
                    seconds: 42
                },
            ]
        );
    }

    #[test]
    fn parses_spacing_used_for_display_lines() {
        assert_eq!(
            parse_progress("  3.2.2024    42   0.5   12:09")[0],
            ProgressRecord {
                day: 3,
                month: 2,
                year: 2024,
                speed: 42,
                errors: 0.5,
                minutes: 12,
                seconds: 9,
            }
        );
    }

    #[test]
    fn rejects_incomplete_or_extra_date_and_duration_fields() {
        let rows = parse_progress("1.2.2024 10 0 1:02\n1.2.2024 10 0 1:02:03\n1.2.2024 10 0");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].seconds, 2);
    }

    #[test]
    fn diagnoses_unrepresentable_rows_and_non_finite_errors() {
        let parsed = parse_progress_detailed(
            "1.2.2024 65536 0 1:02\n1.2.2024 10 NaN 1:02\n1.2.2024 10 -0.1 1:02\n1.2.2024 10 0 1:02",
        );
        assert_eq!(parsed.records.len(), 1);
        assert_eq!(
            parsed
                .diagnostics
                .iter()
                .map(|d| d.line)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
    }

    #[test]
    fn reads_progress_file() {
        let path = temp_file("read");
        fs::write(&path, b"23.11.1978\t123\t1.30\t5:05\r\n").unwrap();
        let rows = read_progress(&path).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].speed, 123);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn reports_missing_progress_file() {
        let path = temp_file("missing");
        let error = read_progress(&path).unwrap_err();
        assert!(matches!(&error, DataError::Io { .. }));
        assert!(error.to_string().contains(path.to_string_lossy().as_ref()));
    }
}
