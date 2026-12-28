use chrono::{DateTime, Local};
use std::path::{Path, PathBuf};

const WINDOWS_RESERVED: &[&str] = &[
    "CON",
    "PRN",
    "AUX",
    "NUL",
    "CONIN$",
    "CONOUT$",
    "COM1",
    "COM2",
    "COM3",
    "COM4",
    "COM5",
    "COM6",
    "COM7",
    "COM8",
    "COM9",
    "COM\u{00B9}",
    "COM\u{00B2}",
    "COM\u{00B3}",
    "LPT1",
    "LPT2",
    "LPT3",
    "LPT4",
    "LPT5",
    "LPT6",
    "LPT7",
    "LPT8",
    "LPT9",
    "LPT\u{00B9}",
    "LPT\u{00B2}",
    "LPT\u{00B3}",
];

// Byte caps stay safely under macOS APFS / Linux ext4 NAME_MAX (255 UTF-8 bytes) even for
// 3-4 byte CJK/emoji sequences, leaving headroom for `.{ext}` and ` (999)` deduplication suffixes.
const MAX_SEGMENT_BYTES: usize = 180;
const MAX_GAME_BYTES: usize = 100;

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    &s[..end]
}

fn sanitize_segment_with_budget(input: &str, max_bytes: usize, empty_fallback: &str) -> String {
    let cleaned: String = input
        .chars()
        .map(|ch| match ch {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();

    let trimmed = cleaned.trim_matches(|c: char| c.is_whitespace() || c == '.');
    if trimmed.is_empty() {
        return empty_fallback.to_string();
    }

    let capped = truncate_utf8_bytes(trimmed, max_bytes)
        .trim_matches(|c: char| c.is_whitespace() || c == '.');
    if capped.is_empty() {
        return empty_fallback.to_string();
    }

    let upper = capped.to_ascii_uppercase();
    let stem = upper.split('.').next().unwrap_or("").trim();
    if WINDOWS_RESERVED.contains(&stem) {
        let prefixed = format!("_{capped}");
        truncate_utf8_bytes(&prefixed, max_bytes)
            .trim_matches(|c: char| c.is_whitespace() || c == '.')
            .to_string()
    } else {
        capped.to_string()
    }
}

#[derive(Debug, Clone)]
pub struct NamingContext {
    pub game_name: String,
    pub timestamp: DateTime<Local>,
    pub tag: Option<String>,
    pub ext: String,
}

impl NamingContext {
    pub fn new(game_name: impl Into<String>, timestamp: DateTime<Local>) -> Self {
        Self {
            game_name: game_name.into(),
            timestamp,
            tag: None,
            ext: "mp4".into(),
        }
    }
}

/// Strips Windows local extended-length (`\\?\X:\`) verbatim prefixes (preserving `\\?\UNC\` as `\\`)
/// and canonicalizes existing paths so SQLite `file_path` records stay consistent across writers.
pub fn normalize_clip_path(path: &Path) -> String {
    // A pending destination or a recording moved off disk still belongs
    // to the same library path. Expand Windows short names and directory
    // aliases in the existing part, even before a game folder is created.
    let resolved = path
        .ancestors()
        .find_map(|base| {
            if base.as_os_str().is_empty() {
                return None;
            }
            let mut full = std::fs::canonicalize(base).ok()?;
            if base != path {
                full.push(path.strip_prefix(base).ok()?);
            }
            Some(full)
        })
        .unwrap_or_else(|| path.to_owned());
    let raw = resolved.to_string_lossy();
    #[cfg(target_os = "windows")]
    {
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{}", rest.replace('/', "\\"))
        } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
            let b = rest.as_bytes();
            if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
                rest.replace('/', "\\")
            } else {
                raw.replace('/', "\\")
            }
        } else {
            raw.replace('/', "\\")
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        raw.into_owned()
    }
}

/// Sanitizes an arbitrary game name or filename segment so it is safe on both Windows NTFS and macOS APFS.
pub fn sanitize_filename_segment(input: &str) -> String {
    sanitize_segment_with_budget(input, MAX_SEGMENT_BYTES, "Desktop")
}

/// Renders a clip destination path from the base directory, NVIDIA-style game subfolder option, and naming template.
///
/// Supported placeholders: `{game}`, `{date}`, `{time}`, `{ms}`, `{year}`, `{month}`, `{day}`, `{tag}`, `{ext}`.
pub fn render_clip_path(
    base_dir: &Path,
    nvidia_folder_structure: bool,
    template: &str,
    ctx: &NamingContext,
) -> PathBuf {
    let game = sanitize_segment_with_budget(&ctx.game_name, MAX_GAME_BYTES, "Desktop");
    let date = ctx.timestamp.format("%Y.%m.%d").to_string();
    let time = ctx.timestamp.format("%H.%M.%S").to_string();
    let ms = format!("{:02}", ctx.timestamp.timestamp_subsec_millis() / 10);
    let year = ctx.timestamp.format("%Y").to_string();
    let month = ctx.timestamp.format("%m").to_string();
    let day = ctx.timestamp.format("%d").to_string();
    let tag = ctx
        .tag
        .as_deref()
        .map(|t| sanitize_segment_with_budget(t, 48, ""))
        .unwrap_or_default();
    let ext_clean: String = ctx
        .ext
        .trim()
        .trim_start_matches('.')
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(16)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let ext = if ext_clean.is_empty() {
        "mp4".to_string()
    } else {
        ext_clean
    };

    // Single-pass placeholder substitution so literal `{date}`/`{tag}`/`{ext}` inside game names
    // or tags are never re-expanded.
    let mut rendered = String::with_capacity(template.len() + game.len() + 32);
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        rendered.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('}') {
            let key = &after_open[..close];
            if let Some(inner) = key.find('{') {
                // Unmatched `{` before a subsequent `{placeholder}`: emit literal prefix and
                // resume parsing at the inner `{` so `{game}`/`{date}` still expand cleanly.
                rendered.push_str(&rest[open..open + 1 + inner]);
                rest = &after_open[inner..];
                continue;
            }
            match key {
                "game" => rendered.push_str(&game),
                "date" => rendered.push_str(&date),
                "time" => rendered.push_str(&time),
                "ms" => rendered.push_str(&ms),
                "year" => rendered.push_str(&year),
                "month" => rendered.push_str(&month),
                "day" => rendered.push_str(&day),
                "tag" => rendered.push_str(&tag),
                "ext" => rendered.push_str(&ext),
                _ => {
                    rendered.push('{');
                    rendered.push_str(key);
                    rendered.push('}');
                }
            }
            rest = &after_open[close + 1..];
        } else {
            rendered.push_str(&rest[open..]);
            rest = "";
            break;
        }
    }
    rendered.push_str(rest);

    let expected_suffix = format!(".{ext}");
    let stripped = rendered
        .trim()
        .strip_suffix(&expected_suffix)
        .or_else(|| {
            let lower = rendered.trim().to_ascii_lowercase();
            if lower.ends_with(&expected_suffix) {
                let end = rendered.trim().len() - expected_suffix.len();
                rendered.trim().get(..end)
            } else {
                None
            }
        })
        .unwrap_or(rendered.trim());
    let stem = sanitize_segment_with_budget(stripped, MAX_SEGMENT_BYTES, "Desktop");
    let final_file_name = format!("{stem}{expected_suffix}");

    if nvidia_folder_structure {
        base_dir.join(&game).join(final_file_name)
    } else {
        base_dir.join(final_file_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn renders_nvidia_compatible_path() {
        let ts = Local
            .with_ymd_and_hms(2026, 11, 27, 14, 5, 9)
            .single()
            .expect("valid local ts");
        let ctx = NamingContext::new("Counter-Strike 2", ts);
        let path = render_clip_path(
            Path::new("/Videos"),
            true,
            "{game} {date} - {time}.{ms}.DVR.mp4",
            &ctx,
        );
        assert_eq!(
            path,
            PathBuf::from("/Videos")
                .join("Counter-Strike 2")
                .join("Counter-Strike 2 2026.11.27 - 14.05.09.00.DVR.mp4")
        );
    }

    #[test]
    fn normalize_destinations_before_and_after_the_recording_exists() {
        let temp = tempfile::tempdir().unwrap();
        let child = temp.path().join("existing");
        std::fs::create_dir(&child).unwrap();
        let path = child.join("..").join("New Game").join("clip.mp4");
        let before = normalize_clip_path(&path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"test").unwrap();
        let saved = normalize_clip_path(&path);
        assert_eq!(saved, before);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(normalize_clip_path(&path), saved);
    }

    #[test]
    fn enforces_expected_extension_even_when_dots_present() {
        let ts = Local
            .with_ymd_and_hms(2026, 11, 27, 14, 5, 9)
            .single()
            .expect("valid local ts");
        let ctx = NamingContext::new("Game", ts);
        let path = render_clip_path(Path::new("/Videos"), false, "{game} {date}.bat", &ctx);
        assert!(path.to_string_lossy().ends_with(".mp4"));
    }

    #[test]
    fn sanitizes_illegal_and_reserved_names() {
        assert_eq!(sanitize_filename_segment("   "), "Desktop");
        assert_eq!(sanitize_filename_segment("...hidden"), "hidden");
        assert_eq!(sanitize_filename_segment("CON"), "_CON");
        assert_eq!(sanitize_filename_segment("CON .txt"), "_CON .txt");
        assert_eq!(
            sanitize_filename_segment("Apex: Legends?"),
            "Apex_ Legends_"
        );
        assert_eq!(sanitize_filename_segment("Game..."), "Game");
    }
}
