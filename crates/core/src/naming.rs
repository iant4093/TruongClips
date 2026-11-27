use chrono::{DateTime, Local};
use std::path::{Path, PathBuf};

const WINDOWS_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

const MAX_SEGMENT_CHARS: usize = 120;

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

/// Sanitizes an arbitrary game name or filename segment so it is safe on both Windows NTFS and macOS APFS.
pub fn sanitize_filename_segment(input: &str) -> String {
    let cleaned: String = input
        .chars()
        .map(|ch| match ch {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();

    let trimmed = cleaned
        .trim()
        .trim_start_matches('.')
        .trim_end_matches('.')
        .trim();
    if trimmed.is_empty() {
        return "Desktop".to_string();
    }

    let capped: String = trimmed.chars().take(MAX_SEGMENT_CHARS).collect();
    let capped = capped.trim().trim_end_matches('.').trim();
    if capped.is_empty() {
        return "Desktop".to_string();
    }

    let upper = capped.to_ascii_uppercase();
    let stem = upper.split('.').next().unwrap_or("").trim();
    if WINDOWS_RESERVED.contains(&stem) {
        format!("_{capped}")
    } else {
        capped.to_string()
    }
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
    let game = sanitize_filename_segment(&ctx.game_name);
    let date = ctx.timestamp.format("%Y.%m.%d").to_string();
    let time = ctx.timestamp.format("%H.%M.%S").to_string();
    let ms = format!("{:02}", ctx.timestamp.timestamp_subsec_millis() / 10);
    let year = ctx.timestamp.format("%Y").to_string();
    let month = ctx.timestamp.format("%m").to_string();
    let day = ctx.timestamp.format("%d").to_string();
    let tag = ctx
        .tag
        .as_deref()
        .map(sanitize_filename_segment)
        .unwrap_or_default();
    let ext = sanitize_filename_segment(&ctx.ext).to_ascii_lowercase();

    let rendered = template
        .replace("{game}", &game)
        .replace("{date}", &date)
        .replace("{time}", &time)
        .replace("{ms}", &ms)
        .replace("{year}", &year)
        .replace("{month}", &month)
        .replace("{day}", &day)
        .replace("{tag}", &tag)
        .replace("{ext}", &ext);

    let file_name = sanitize_filename_segment(&rendered);
    let expected_suffix = format!(".{ext}");
    let final_file_name = if file_name.to_ascii_lowercase().ends_with(&expected_suffix) {
        file_name
    } else {
        format!("{file_name}.{ext}")
    };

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
