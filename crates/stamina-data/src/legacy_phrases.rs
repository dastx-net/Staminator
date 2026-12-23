//! Sentence indexing for original Stamina phrase files.
//!
//! The start and length rules follow `CTextBase::search_phrase` in Text.cpp.
//! The caller supplies the layout's explicit `Caps` set from Layouts.ini.

const MIN_LENGTH: usize = 10;
const MAX_LENGTH: usize = 200;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Extraction {
    pub phrases: Vec<String>,
    /// Candidate starts rejected by the legacy indexing rules.
    pub skipped: usize,
}

/// Find the explicit `Caps` value in the layout extension section.
/// Missing keys are not replaced by a guessed alphabet.
pub fn parse_caps(layouts_ini: &str, extension: &str) -> Option<String> {
    let mut selected = false;
    let mut caps = None;
    for line in layouts_ini.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if let Some(section) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            selected = section.trim().eq_ignore_ascii_case(extension);
        } else if selected {
            if let Some((key, value)) = line.split_once('=') {
                if key.trim().eq_ignore_ascii_case("Caps") {
                    caps = Some(value.trim().to_owned());
                }
            }
        }
    }
    caps.filter(|value| !value.is_empty())
}

/// Extract indexable sentences. CRLF, lone CR and LF are treated as line
/// breaks, then converted to spaces so the result fits one-line phrase storage.
/// Lengths are counted as decoded characters (matching single-byte CP1251).
pub fn extract(input: &str, caps: &str) -> Extraction {
    let mut data = Vec::new();
    let mut iter = input.chars().peekable();
    while let Some(ch) = iter.next() {
        if ch == '\0' {
            break;
        }
        if ch == '\r' || ch == '\n' {
            if ch == '\r' && iter.peek() == Some(&'\n') {
                iter.next();
            }
            data.extend(['\r', '\n']);
        } else {
            data.push(ch);
        }
    }
    // Extra sentinels make the original two-character lookahead safe.
    data.extend(['\0', '\0', '\0']);
    let mut out = Extraction::default();
    let mut cursor = 0;
    while let Some((begin, end)) = search(&data, caps, &mut cursor, &mut out.skipped) {
        let mut phrase = String::new();
        let mut i = begin;
        while i < end {
            if data[i] == '\r' && data[i + 1] == '\n' {
                phrase.push(' ');
                i += 2;
            } else {
                phrase.push(data[i]);
                i += 1;
            }
        }
        out.phrases.push(phrase);
    }
    out
}

fn find_break(data: &[char], cursor: &mut usize) -> char {
    loop {
        *cursor += 1;
        let ch = data.get(*cursor).copied().unwrap_or('\0');
        if matches!(ch, '\r' | '.' | '?' | '!' | '\0') {
            return ch;
        }
    }
}

fn search(
    data: &[char],
    caps: &str,
    cursor: &mut usize,
    skipped: &mut usize,
) -> Option<(usize, usize)> {
    let mut sym = *data.get(*cursor)?;
    loop {
        while !caps.contains(sym) || sym == '\0' {
            if sym == '\0' {
                return None;
            }
            if sym == '"' && data[*cursor + 1] != '"' {
                sym = data[*cursor + 1];
                continue;
            }
            *cursor += 1;
            sym = *data.get(*cursor).unwrap_or(&'\0');
        }
        let begin = *cursor;
        if begin > 1 {
            let prev1 = data[begin - 1];
            let prev2 = data[begin - 2];
            if !matches!(prev1, ' ' | '\n' | '\t')
                || !matches!(prev2, ' ' | '.' | '-' | '!' | '?' | '\t' | '\n' | '\r')
            {
                sym = '\0';
            }
        }
        let mut garbage = 0usize;
        let mut again = false;
        while sym != '\0' {
            sym = find_break(data, cursor);
            if sym == '\0' {
                *skipped += 1;
                return None;
            }
            if cursor.saturating_sub(begin).saturating_sub(garbage) >= MAX_LENGTH {
                if sym != '\r' && matches!(data[*cursor + 1], ' ' | '\r') {
                    again = true;
                }
                break;
            }
            if sym == '\r' {
                if data[*cursor + 1] == '\n' {
                    garbage += 2;
                } else {
                    break;
                }
                if data[*cursor + 2] == '\r' {
                    again = true;
                    break;
                }
                if data[*cursor - 1] != ' ' {
                    if data[*cursor - 1] == '-' && *cursor >= 2 && data[*cursor - 2] != ' ' {
                        garbage += 2;
                    }
                    garbage -= 1;
                }
            } else {
                *cursor += 1;
                sym = data[*cursor];
                if !matches!(sym, '\r' | ' ' | '.' | '"' | '\0') {
                    break;
                }
                if cursor.saturating_sub(begin).saturating_sub(garbage) >= MIN_LENGTH {
                    return Some((begin, *cursor));
                }
                again = true;
                break;
            }
        }
        *skipped += 1;
        if again {
            continue;
        }
        loop {
            sym = find_break(data, cursor);
            if sym == '\r' {
                if data[*cursor + 2] == '\r' {
                    break;
                }
            } else if sym == '\0' || matches!(data[*cursor + 1], ' ' | '\r') {
                break;
            }
        }
        if sym == '\0' {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_caps_by_extension_and_does_not_guess() {
        let ini = "[LAYOUTS]\n00000409=en,en,English,abc\n[EN]\nCaps=ABCD\n[ru]\nCaps=АБВЁ\n";
        assert_eq!(parse_caps(ini, "en"), Some("ABCD".into()));
        assert_eq!(parse_caps(ini, "RU"), Some("АБВЁ".into()));
        assert_eq!(parse_caps(ini, "unknown"), None);
        assert_eq!(parse_caps("[en]\nKeys=abc", "en"), None);
    }

    #[test]
    fn second_character_start_matches_original_boundary_condition() {
        // Text.cpp::search_phrase checks preceding characters only for begin > 1.
        let result = extract("xHello world.", "ABCDEFGHIJKLMNOPQRSTUVWXYZ");
        assert_eq!(result.phrases, ["Hello world."]);
    }

    #[test]
    fn extracts_multiple_sentences_on_a_line_and_russian_text() {
        let caps = "ABCDEFGHIJKLMNOPQRSTUVWXYZАБВГДЕЁЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯ";
        let result = extract(
            "First example sentence. Second example sentence! Привет, как дела?",
            caps,
        );
        assert_eq!(
            result.phrases,
            [
                "First example sentence.",
                "Second example sentence!",
                "Привет, как дела?"
            ]
        );
        assert_eq!(result.skipped, 0);
    }

    #[test]
    fn joins_wrapped_lines_without_losing_either_side() {
        let result = extract(
            "A sentence across\r\ntwo lines here. Another one on\nnext line!",
            "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
        );
        assert_eq!(
            result.phrases,
            [
                "A sentence across two lines here.",
                "Another one on next line!"
            ]
        );
    }

    #[test]
    fn rejects_short_long_and_unterminated_candidates_and_uses_caps() {
        let long = format!("A{}. A valid sentence follows.", "x".repeat(201));
        let result = extract(&long, "ABCDEFGHIJKLMNOPQRSTUVWXYZ");
        assert_eq!(result.phrases, ["A valid sentence follows."]);
        assert!(result.skipped > 0);
        let result = extract(
            "Tiny. A complete sentence. Last incomplete",
            "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
        );
        assert_eq!(result.phrases, ["A complete sentence."]);
        assert_eq!(result.skipped, 2);
        assert!(extract("Hello, complete sentence.", "ABC")
            .phrases
            .is_empty());
    }

    #[test]
    fn honors_punctuation_boundaries_and_quotes() {
        let result = extract(
            "\"Quoted sentence here.\" Another sentence here! Number 3.14 stays together.",
            "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
        );
        assert_eq!(result.phrases, ["\"Quoted sentence here."]);
        assert!(result.skipped > 0);
    }

    #[test]
    fn joins_hyphenated_line_wraps_and_stops_at_legacy_nul_terminator() {
        let result = extract(
            "A sentence with a hyphen-\nated word continues here.\0Ignored sentence here.",
            "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
        );
        assert_eq!(
            result.phrases,
            ["A sentence with a hyphen- ated word continues here."]
        );
        assert_eq!(result.skipped, 0);
    }
}
