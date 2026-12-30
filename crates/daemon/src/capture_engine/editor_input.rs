//! A small audio-only input for the first editor open. Copy the packets
//! as they pass through the existing save. No second read of the game,
//! audio encoding, or changes to the primary MP4's output options.
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use truongclips_core::ClipRecord;
use truongclips_media::ffmpeg::CachedMix;
use truongclips_media::MediaError;

// Only the newest jobs can have inputs left in the 128 MiB compact cache.
// Never hold this lock for a disk operation or FFmpeg invocation.
static PREVIEWS: Mutex<VecDeque<CachedMix>> = Mutex::new(VecDeque::new());

#[derive(Default)]
pub(crate) struct EditorInput(Option<tempfile::TempPath>);

impl EditorInput {
    pub fn new(cache: &Path) -> Self {
        let dir = cache.join("previews").join("audio_stems");
        let input = std::fs::create_dir_all(&dir)
            .and_then(|()| {
                tempfile::Builder::new()
                    .prefix("mux-")
                    .suffix(".tmp")
                    .tempfile_in(&dir)
            })
            .map(|file| file.into_temp_path());
        Self(input.ok())
    }

    pub fn publish(self, video: &Path, row: &ClipRecord) {
        if let Some(file) = self.0 {
            if let Some(root) = file.parent() {
                if let Some(mix) = truongclips_media::ffmpeg::cache_editor_input(
                    &file,
                    &root.join(&row.id),
                    video,
                    row.duration_ms,
                ) {
                    if let Ok(mut q) = PREVIEWS.lock() {
                        if q.len() == 32 {
                            q.pop_front();
                        }
                        q.push_back(mix);
                    }
                }
            }
        }
    }

    pub(crate) fn next_preview() -> Option<CachedMix> {
        PREVIEWS.lock().ok()?.pop_back()
    }

    #[cfg(test)]
    pub(super) fn publish_test(self, video: &Path, target: &Path, duration_ms: i64) {
        truongclips_media::ffmpeg::cache_editor_input(&self.0.unwrap(), target, video, duration_ms);
    }

    pub(super) fn run(
        &mut self,
        args: &[String],
        cancel: Option<&AtomicBool>,
        run: impl Fn(&[String]) -> Result<(), MediaError>,
    ) -> Result<(), MediaError> {
        let Some(path) = self.0.as_ref() else {
            return run(args);
        };
        let mut both = args.to_vec();
        // An optional map with no matches can select video automatically.
        // A silent source must fall back before FFmpeg starts a video encoder.
        both.extend(["-map", "0:a", "-vn", "-sn", "-dn", "-c:a", "copy"].map(String::from));
        // Output options reset between files. Mirror the trim and edit list
        // so even a partial first GOP has exactly the same audio clock.
        for pair in args.windows(2) {
            if matches!(
                pair[0].as_str(),
                "-avoid_negative_ts" | "-use_editlist" | "-t"
            ) {
                both.extend_from_slice(pair);
            }
        }
        both.extend(["-fs", "33554432", "-f", "mp4"].map(String::from));
        both.push(path.to_string_lossy().into_owned());
        match run(&both) {
            Err(MediaError::CommandFailed { .. })
                if !cancel.is_some_and(|f| f.load(Ordering::Acquire)) =>
            {
                // A full preview volume or an input without audio must not
                // cost the user the save. The primary output is still temporary.
                self.0 = None;
                run(args)
            }
            result => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    #[test]
    fn video_only_does_not_encode_a_second_copy() {
        use truongclips_media::{locate_binary, run_ffmpeg};
        if locate_binary("ffmpeg").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut seed = EditorInput::new(dir.path());
        let out = dir.path().join("silent.mp4");
        let args = [
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=s=32x32:r=5:d=1",
            "-c:v",
            "libx264",
            "-threads",
            "1",
            out.to_str().unwrap(),
        ]
        .map(String::from);
        seed.run(&args, None, run_ffmpeg).unwrap();
        assert!(seed.0.is_none());
        assert!(out.metadata().unwrap().len() > 0);
        assert_eq!(
            std::fs::read_dir(dir.path().join("previews/audio_stems"))
                .unwrap()
                .count(),
            0
        );
    }

    #[test]
    fn secondary_output_failure_retries_only_the_original_save() {
        let dir = tempfile::tempdir().unwrap();
        let mut seed = EditorInput::new(dir.path());
        let args = ["-avoid_negative_ts", "disabled", "-t", "5.25", "main.mp4"].map(String::from);
        let calls = Cell::new(0);
        seed.run(&args, None, |a| {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                assert!(a.starts_with(&args));
                assert!(a[args.len()..]
                    .starts_with(&["-map", "0:a", "-vn", "-sn", "-dn"].map(String::from)));
                assert!(a[args.len()..]
                    .windows(2)
                    .any(|pair| pair == ["-t", "5.25"]));
                Err(MediaError::CommandFailed {
                    status: 1,
                    stderr: "cache full".into(),
                })
            } else {
                assert_eq!(a, args);
                Ok(())
            }
        })
        .unwrap();
        assert_eq!(calls.get(), 2);
        assert!(seed.0.is_none());
        let mut seed = EditorInput::new(dir.path());
        assert!(matches!(
            seed.run(&args, None, |_| Err(MediaError::Cancelled)),
            Err(MediaError::Cancelled)
        ));
    }
}
