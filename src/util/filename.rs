use std::collections::BTreeMap;
use std::path::Path;

use crate::error::{Error, Result};
use crate::log_warn;
use crate::types::FILENAME_FORMAT_BLACKLIST;

/// Room for the longest suffix added to the base name, a fragment file
/// `.f{itag}.frag{seq}.ts` (or `.f{itag}.sqlite-wal`).
pub const SUFFIX_ROOM: usize = 24;
/// Max bytes for the final path component: 255 minus room for the longest
/// suffix appended to the base name.
pub const MAX_FILENAME_LEN: usize = 255 - SUFFIX_ROOM;

/// yt-dlp's full-width lookalike for a character Windows forbids.
fn lookalike(character: char) -> Option<char> {
    Some(match character {
        '<' => '＜',
        '>' => '＞',
        ':' => '：',
        '"' => '″',
        '/' => '⧸',
        '\\' => '⧹',
        '|' => '｜',
        '?' => '？',
        '*' => '＊',
        _ => return None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NameStyle {
    /// Replace forbidden characters with full-width lookalikes instead of `_`.
    pub lookalike: bool,
    /// Make names valid on Windows (`--windows-filenames`). When off, only
    /// path separators and NUL are replaced (`--no-windows-filenames`).
    pub windows: bool,
}

/// Characters replaced when Windows rules are off: path separators (both, on
/// Windows) and NUL, which no filesystem accepts.
fn minimal_forbidden(character: char) -> bool {
    character == '/' || character == '\0' || (cfg!(windows) && character == '\\')
}

/// Replaces characters that are illegal in filenames with `_`, or with
/// yt-dlp's full-width lookalikes when `style.lookalike` is set. With Windows
/// rules, that's `<>:"/\|?*` plus control characters (Go kept control
/// characters); otherwise only path separators and NUL.
pub fn sterilize_filename(text: &str, style: NameStyle) -> String {
    text.chars()
        .map(|character| {
            let replacement = lookalike(character);
            let replace = if style.windows {
                replacement.is_some() || character.is_control()
            } else {
                minimal_forbidden(character)
            };
            match (replace, replacement) {
                (false, _) => character,
                (true, Some(look)) if style.lookalike => look,
                (true, _) => '_',
            }
        })
        .collect()
}

/// Device names Windows reserves regardless of extension.
const WINDOWS_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "COM¹", "COM²", "COM³", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9", "LPT¹",
    "LPT²", "LPT³",
];

fn is_windows_reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("");
    WINDOWS_RESERVED.iter().any(|reserved| reserved.eq_ignore_ascii_case(stem.trim_end()))
}

/// Makes a single file or folder name valid on Windows (used with
/// `--windows-filenames`): no trailing dots/spaces, and no reserved device
/// names like `CON` or `nul.txt`.
pub fn portable_file_name(name: &str) -> String {
    let trimmed = name.trim_end_matches(['.', ' ']);
    let mut out = format!("{trimmed}{}", "_".repeat(name.len() - trimmed.len()));
    if is_windows_reserved(&out) {
        out.insert(0, '_');
    }
    out
}

/// Single-pass `%(key)s` substitution. Keys are case-insensitive; unknown keys
/// are an error. Substituted values are never re-scanned, so titles containing
/// `%(...)s` are inserted literally.
pub fn format_python_map(format: &str, vals: &BTreeMap<String, String>) -> Result<String> {
    let mut out = String::with_capacity(format.len());
    for piece in pieces(format) {
        match piece {
            Piece::Text(text) => out.push_str(text),
            Piece::NotAField(_) => out.push_str("%("),
            Piece::Key(key) => {
                let key = key.to_lowercase();
                let value = vals
                    .get(&key)
                    .ok_or_else(|| Error::InvalidFormat(format!("unknown output format key: '{key}'")))?;
                out.push_str(value);
            }
        }
    }
    Ok(out)
}

enum Piece<'a> {
    Text(&'a str),
    Key(&'a str),
    /// A `%(` that starts no field, with everything after it, which the next
    /// pieces repeat.
    NotAField(&'a str),
}

/// The parts of a template that look like fields but stay as they are, such
/// as `%(title)S` or `%(title).50s`.
pub fn unsupported_fields(format: &str) -> Vec<String> {
    let field = |after: &str| {
        let Some((key, tail)) = after.split_once(')') else { return format!("%({after}") };
        let is_flag = |character: &char| character.is_ascii_digit() || "#+-.".contains(*character);
        let flags: String = tail.chars().take_while(is_flag).collect();
        let kind = tail.chars().find(|character| !is_flag(character)).filter(char::is_ascii_alphabetic);
        format!("%({key}){flags}{}", kind.map_or(String::new(), String::from))
    };
    pieces(format)
        .iter()
        .filter_map(|piece| if let Piece::NotAField(after) = piece { Some(field(after)) } else { None })
        .collect()
}

/// Splits a template into plain text and `%(key)s` fields (key: letters,
/// digits, and `_`).
fn pieces(format: &str) -> Vec<Piece<'_>> {
    let mut out = Vec::new();
    let mut rest = format;
    while let Some((before, after)) = rest.split_once("%(") {
        out.push(Piece::Text(before));
        let key_len =
            after.find(|character: char| !character.is_alphanumeric() && character != '_').unwrap_or(after.len());
        let (key, tail) = after.split_at(key_len);
        match tail.strip_prefix(")s") {
            Some(tail) if !key.is_empty() => {
                out.push(Piece::Key(key));
                rest = tail;
            }
            // Not a field: keep the text and look again right after it.
            _ => {
                out.push(Piece::NotAField(after));
                rest = after;
            }
        }
    }
    out.push(Piece::Text(rest));
    out
}

fn sanitized_vals(vals: &BTreeMap<String, String>, style: NameStyle) -> BTreeMap<String, String> {
    vals.iter()
        .map(|(key, value)| {
            let blacklisted = FILENAME_FORMAT_BLACKLIST.iter().any(|blocked| blocked.eq_ignore_ascii_case(key.trim()));
            let safe = if blacklisted {
                String::new()
            } else {
                let cleaned = sterilize_filename(value, style);
                if cleaned == ".." { "__".to_string() } else { cleaned }
            };
            (key.clone(), safe)
        })
        .collect()
}

/// Fills the output template with sanitized values without truncating or
/// warning, used to measure directory length before choosing a path budget.
pub fn format_filename_untruncated(format: &str, vals: &BTreeMap<String, String>, style: NameStyle) -> Result<String> {
    format_python_map(format, &sanitized_vals(vals, style))
}

/// Fills the output template with sanitized values. Blacklisted keys expand to
/// an empty string. If the resulting file name is longer than
/// `MAX_FILENAME_LEN` bytes, or than `max_units` UTF-16 units (the room
/// Windows' MAX_PATH leaves, see `output::final_location`), the title is
/// shortened to fit.
pub fn format_filename(
    format: &str,
    vals: &BTreeMap<String, String>,
    style: NameStyle,
    max_units: Option<usize>,
) -> Result<String> {
    let mut fname_vals = sanitized_vals(vals, style);

    let out = format_python_map(format, &fname_vals)?;
    let raw_base = Path::new(&out).file_name().map_or("", |name| name.to_str().unwrap_or(""));
    // Literal characters in the template (e.g. `:` with --lookalike-chars)
    // expand when `final_location` sterilizes the base name, so measure after
    // sterilizing.
    let base = sterilize_filename(raw_base, style);
    // `final_location` prefixes `_` to these after truncation.
    let extra = usize::from(base.starts_with('-') || (style.windows && is_windows_reserved(&base)));
    let mut over_bytes = (base.len() + extra).saturating_sub(MAX_FILENAME_LEN);
    let mut over_units = max_units.map_or(0, |limit| (base.encode_utf16().count() + extra).saturating_sub(limit));
    if over_bytes == 0 && over_units == 0 {
        return Ok(out);
    }

    log_warn!("Formatted filename is too long. Truncating the title to try and fix.");
    if let Some(title) = fname_vals.get_mut("title") {
        // The title may appear several times in the base name.
        let occurrences = pieces(Path::new(format).file_name().map_or("", |name| name.to_str().unwrap_or("")))
            .iter()
            .filter(|piece| matches!(piece, Piece::Key(key) if key.eq_ignore_ascii_case("title")))
            .count()
            .max(1);
        over_bytes = over_bytes.div_ceil(occurrences);
        over_units = over_units.div_ceil(occurrences);
        while over_bytes > 0 || over_units > 0 {
            let Some(character) = title.pop() else { break };
            over_bytes = over_bytes.saturating_sub(character.len_utf8());
            over_units = over_units.saturating_sub(character.len_utf16());
        }
    }
    format_python_map(format, &fname_vals)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vals(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(key, value)| (key.to_string(), value.to_string())).collect()
    }

    const WIN: NameStyle = NameStyle { lookalike: false, windows: true };
    const MIN: NameStyle = NameStyle { lookalike: false, windows: false };

    #[test]
    fn portable_names() {
        assert_eq!(portable_file_name("normal title"), "normal title");
        assert_eq!(portable_file_name("dots.. "), "dots___");
        assert_eq!(portable_file_name("CON"), "_CON");
        assert_eq!(portable_file_name("nul.txt"), "_nul.txt");
        assert_eq!(portable_file_name("Com1"), "_Com1");
        assert_eq!(portable_file_name("CONSOLE"), "CONSOLE");
        assert_eq!(portable_file_name("LPT10"), "LPT10");
        assert_eq!(portable_file_name("conin$"), "_conin$");
        assert_eq!(portable_file_name("COM¹.ts"), "_COM¹.ts");
    }

    #[test]
    fn filename_truncates_long_title() {
        let title = "あ".repeat(200); // 600 bytes
        let values = vals(&[("title", &title), ("id", "abcdefghijk")]);
        let out = format_filename("out/%(title)s [%(id)s]", &values, WIN, None).unwrap();
        let base = Path::new(&out).file_name().unwrap().to_str().unwrap();
        assert!(base.len() <= MAX_FILENAME_LEN, "{}", base.len());
        assert!(base.len() + ".f315.frag1234567.ts".len() <= 255);
        assert!(base.len() + ".f315.sqlite-wal".len() <= 255);
        assert!(base.ends_with(" [abcdefghijk]"));

        let values = vals(&[("title", &title)]);
        let out = format_filename("%(title)s %(title)s", &values, MIN, None).unwrap();
        assert!(out.len() <= MAX_FILENAME_LEN, "{}", out.len());
    }
}
