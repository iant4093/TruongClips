//! Errors and crashes only, in `logs/errors.log`, for "Copy details" in Settings › About.
//!
//! The file stays under about 1 MB (the oldest half goes when it would grow past that), the same
//! message is written at most once a minute, and sign-ins, tokens, the user's home folder and
//! user name are removed before anything is written.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Past this size `errors.log` becomes `errors.old.log`, so both together stay near 1 MB.
const ROTATE_AT: u64 = 512 * 1024;
const OLD_FILE_NAME: &str = "errors.old.log";
const FILE_NAME: &str = "errors.log";
const REPEAT_WINDOW: Duration = Duration::from_secs(60);
/// Words whose value is a secret: what follows them is removed.
const SECRET_WORDS: [&str; 10] = [
    "token",
    "secret",
    "password",
    "passwd",
    "authorization",
    "bearer",
    "api_key",
    "apikey",
    "api-key",
    "cookie",
];
/// A run of this many token-like characters is treated as a key or token.
const LONG_RUN: usize = 40;

struct Recent {
    lines: Vec<(String, Instant)>,
}

static STATE: Mutex<Recent> = Mutex::new(Recent { lines: Vec::new() });

pub fn log_path() -> PathBuf {
    crate::layout::logs_dir_now().join(FILE_NAME)
}

/// Writes one error line (`source` names the part of the app).
pub fn record(source: &str, message: &str) {
    record_to(&log_path(), source, message);
}

fn record_to(path: &Path, source: &str, message: &str) {
    let clean = redact(message.trim());
    if clean.is_empty() {
        return;
    }
    let Ok(mut state) = STATE.lock() else {
        return;
    };
    let now = Instant::now();
    state
        .lines
        .retain(|(_, at)| now.duration_since(*at) < REPEAT_WINDOW);
    let key = format!("{source}\u{0}{clean}");
    if state.lines.iter().any(|(k, _)| *k == key) {
        return;
    }
    if state.lines.len() >= 256 {
        state.lines.remove(0);
    }
    state.lines.push((key, now));
    let line = format!(
        "{} [{source}] {}\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
        clean.replace(['\r', '\n'], " ")
    );
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let size = fs::metadata(path).map_or(0, |m| m.len());
    if size > 0 && size + line.len() as u64 > ROTATE_AT {
        // A rename, so the recorder and the window can both write without rewriting the file.
        let _ = fs::rename(path, path.with_file_name(OLD_FILE_NAME));
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// The newest `max` lines, newest last.
pub fn recent(max: usize) -> Vec<String> {
    recent_from(&log_path(), max)
}

fn recent_from(path: &Path, max: usize) -> Vec<String> {
    let old = fs::read_to_string(path.with_file_name(OLD_FILE_NAME)).unwrap_or_default();
    let text = old + &fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(max)..]
        .iter()
        .map(|l| (*l).to_string())
        .collect()
}

/// Records a crash (a panic) of this program before it ends.
pub fn install_panic_hook(source: &'static str) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let place = info
            .location()
            .map(|l| format!(" at {}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let what = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown".into());
        record(source, &format!("Crashed: {what}{place}"));
        previous(info);
    }));
}

fn user_markers() -> Vec<(String, &'static str)> {
    let mut out = Vec::new();
    if let Some(home) = directories::BaseDirs::new().map(|d| d.home_dir().display().to_string()) {
        if home.len() > 3 {
            out.push((home.replace('\\', "/"), "~"));
            out.push((home, "~"));
        }
    }
    for var in ["USER", "USERNAME"] {
        if let Ok(name) = std::env::var(var) {
            if name.chars().count() >= 3 {
                out.push((name, "<user>"));
            }
        }
    }
    out
}

/// Removes secrets and personal names from one message.
pub fn redact(message: &str) -> String {
    let mut text = message.to_string();
    for (needle, with) in user_markers() {
        text = text.replace(&needle, with);
    }
    let text = remove_secret_values(&text);
    remove_long_runs(&text)
}

fn remove_secret_values(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        let hit = SECRET_WORDS.iter().find(|w| lower[i..].starts_with(*w));
        if let Some(word) = hit {
            let mut j = i + word.len();
            // Skip the joiner (`=`, `:`, spaces, quotes), then drop the value.
            let joiner_start = j;
            while j < bytes.len() && matches!(bytes[j], b'=' | b':' | b' ' | b'"' | b'\'') {
                j += 1;
            }
            let value_start = j;
            let value_end = |mut k: usize| {
                while k < bytes.len()
                    && !bytes[k].is_ascii_whitespace()
                    && !matches!(bytes[k], b'"' | b'\'' | b',' | b';' | b'&' | b')')
                {
                    k += 1;
                }
                k
            };
            j = value_end(j);
            // "Authorization: Bearer <value>": the scheme word is followed by the real secret.
            let scheme = lower[value_start..j].to_string();
            if (scheme == "bearer" || scheme == "basic") && j < bytes.len() && bytes[j] == b' ' {
                j = value_end(j + 1);
            }
            out.push_str(&text[i..joiner_start]);
            if j > value_start && joiner_start < value_start {
                out.push_str(&text[joiner_start..value_start]);
                out.push_str("<removed>");
                i = j;
            } else {
                i = joiner_start;
            }
            continue;
        }
        let ch = text[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn remove_long_runs(text: &str) -> String {
    let is_tokenish = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '_' | '-' | '=');
    let mut out = String::with_capacity(text.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        if run.chars().count() >= LONG_RUN {
            out.push_str("<removed>");
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for c in text.chars() {
        if is_tokenish(c) {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn removes_secrets_and_keeps_the_message() {
        let msg = "Upload failed: token=abc123 password: hunter2 Authorization: Bearer xyz \
                   key aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa end";
        let clean = redact(msg);
        assert!(clean.starts_with("Upload failed: token=<removed>"));
        assert!(!clean.contains("abc123"));
        assert!(!clean.contains("hunter2"));
        assert!(!clean.contains("xyz"));
        assert!(!clean.contains("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        assert!(clean.ends_with("end"));
        assert_eq!(
            redact("Couldn't open the recorder"),
            "Couldn't open the recorder"
        );
    }

    #[test]
    fn keeps_the_file_small_and_skips_repeats() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("logs").join("errors.log");
        record_to(&path, "test", "first problem");
        record_to(&path, "test", "first problem");
        assert_eq!(recent_from(&path, 10).len(), 1);

        let filler = "word ".repeat(40);
        for i in 0..8_000 {
            record_to(&path, "fill", &format!("{i} {filler}"));
        }
        let size = fs::metadata(&path).unwrap().len();
        let old = fs::metadata(path.with_file_name(OLD_FILE_NAME))
            .unwrap()
            .len();
        assert!(size <= ROTATE_AT, "log grew to {size} bytes");
        assert!(old <= ROTATE_AT, "old log grew to {old} bytes");
        let newest = recent_from(&path, 1);
        assert!(newest[0].contains("7999"));
    }
}

/// Sends tracing output to stderr as before, and also keeps every warning and error in
/// `errors.log` so it can be copied from About. Call once, early in `main`.
pub fn init_tracing(source: &'static str, default_filter: &str) {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::EnvFilter;

    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .with(ProblemLayer { source })
        .try_init();
}

struct ProblemLayer {
    source: &'static str,
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ProblemLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let level = *event.metadata().level();
        if level != tracing::Level::ERROR && level != tracing::Level::WARN {
            return;
        }
        let mut text = MessageText::default();
        event.record(&mut text);
        if text.0.is_empty() {
            return;
        }
        record(self.source, &text.0);
    }
}

#[derive(Default)]
struct MessageText(String);

impl tracing::field::Visit for MessageText {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write as _;
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        } else {
            let sep = if self.0.is_empty() { "" } else { " " };
            let _ = write!(self.0, "{sep}{}={value:?}", field.name());
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.0.push_str(value);
        } else {
            self.record_debug(field, &value);
        }
    }
}
