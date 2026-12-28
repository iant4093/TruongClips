//! Only disposable Quick Share renders live here. Copied and saved files are
//! user exports, outside this directory, and are never touched by cleanup.
use crate::state::has_no_symlink_ancestors;
use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone)]
pub struct Preview {
    pub clip_id: String,
    pub source_revision: String,
    pub preset: String,
    pub path: PathBuf,
    pub stamp: String,
}
#[derive(Default, serde::Serialize)]
pub struct Usage {
    pub bytes: u64,
    pub unused: u64,
}
const BUDGET: u64 = 256 * 1024 * 1024;

pub fn destination(cache: &Path) -> io::Result<PathBuf> {
    let root = cache.join("share-previews");
    if !has_no_symlink_ancestors(&root) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    fs::create_dir_all(&root)?;
    if !has_no_symlink_ancestors(&root) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(root.join(format!("render-{}.mp4", uuid::Uuid::new_v4())))
}

fn owned(name: &str, prefix: &str, suffix: &str) -> bool {
    name.strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix(suffix))
        .is_some_and(|id| id.len() == 36 && uuid::Uuid::parse_str(id).is_ok())
}

pub enum Cleanup {
    Inspect,
    Clear,
    Startup,
    Prune,
}
pub fn maintain(cache: &Path, active: &HashSet<PathBuf>, mode: Cleanup) -> io::Result<Usage> {
    let root = cache.join("share-previews");
    if !has_no_symlink_ancestors(&root) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Usage::default()),
        Err(e) => return Err(e),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if matches!(mode, Cleanup::Startup) && owned(&name, ".truongclips-", ".tmp.mp4") {
            let _ = fs::remove_file(entry.path());
        } else if owned(&name, "render-", ".mp4") {
            let meta = entry.metadata()?;
            files.push((meta.modified()?, meta.len(), entry.path()));
        }
    }
    files.sort_unstable_by_key(|file| std::cmp::Reverse(file.0));
    let mut usage = Usage::default();
    for (modified, bytes, path) in files {
        let idle = !active.contains(&path);
        let expired = modified
            .elapsed()
            .is_ok_and(|age| age > Duration::from_secs(24 * 3600));
        let discard = match mode {
            Cleanup::Inspect => false,
            Cleanup::Clear => true,
            Cleanup::Startup | Cleanup::Prune => {
                expired || usage.bytes.saturating_add(bytes) > BUDGET
            }
        };
        if idle && discard && fs::remove_file(&path).is_ok() {
            continue;
        }
        usage.bytes = usage.bytes.saturating_add(bytes);
        if idle {
            usage.unused = usage.unused.saturating_add(bytes);
        }
    }
    Ok(usage)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cleaning_spares_playing_renders_and_every_export() {
        let cache = std::env::temp_dir().join(format!("tc-share-{}", uuid::Uuid::new_v4()));
        let open = destination(&cache).unwrap();
        let idle = destination(&cache).unwrap();
        let foreign = open.with_file_name("manual.mp4");
        let export = cache.join("kept.mp4");
        for p in [&open, &idle, &foreign, &export] {
            fs::write(p, b"123").unwrap();
        }
        let active = HashSet::from([open.clone()]);
        let usage = maintain(&cache, &active, Cleanup::Inspect).unwrap();
        assert_eq!((usage.bytes, usage.unused), (6, 3));
        let remaining = maintain(&cache, &active, Cleanup::Clear).unwrap();
        assert_eq!((remaining.bytes, remaining.unused), (3, 0));
        assert!(!idle.exists());
        for p in [&open, &foreign, &export] {
            assert_eq!(fs::read(p).unwrap(), b"123");
        }
        fs::remove_dir_all(cache).unwrap();
    }
}
