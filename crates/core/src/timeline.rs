//! Source times are milliseconds. Every output uses the same half-open
//! intervals, including caption text, the search index, and bookmarks.
use crate::{CaptionSegment, CaptionWord, ClipEditPayload, TimeRangeMs};

const MAX_RANGES: usize = 64;
const MIN_OUTPUT_MS: i64 = 200;
pub const OPEN_END: i64 = i64::MAX / 4;

#[derive(Debug)]
pub struct EditTimeline {
    pub start: i64,
    pub end: i64,
    pub unbounded: bool,
    pub kept: Vec<(i64, i64)>,
}

impl EditTimeline {
    pub fn new(edit: &ClipEditPayload, duration_ms: i64) -> Result<Self, &'static str> {
        if edit.middle_cuts.len() > MAX_RANGES {
            return Err("Remove or combine cuts. A clip can have up to 64 cuts.");
        }
        if edit.tracks.iter().any(|t| t.spot_mutes.len() > MAX_RANGES) {
            return Err("Remove or combine mutes. Each track can have up to 64 muted sections.");
        }
        if edit
            .middle_cuts
            .iter()
            .chain(edit.tracks.iter().flat_map(|t| t.spot_mutes.iter()))
            .any(|r| r.start_ms < 0 || r.end_ms <= r.start_ms || r.end_ms >= OPEN_END)
        {
            return Err("Check the start and end of each cut and muted section.");
        }
        let start = edit.trim_start_ms;
        let unbounded = duration_ms <= 0 && edit.trim_end_ms.is_none();
        let limit = if duration_ms > 0 {
            duration_ms
        } else {
            OPEN_END
        };
        let end = edit.trim_end_ms.unwrap_or(limit).min(limit);
        if !(0..OPEN_END).contains(&start) || end > OPEN_END || end <= start {
            return Err("Choose a trim range inside the clip.");
        }
        let kept = compute_kept_intervals_rel(start, end, &edit.middle_cuts);
        if kept.iter().map(|(s, e)| e - s).sum::<i64>() < MIN_OUTPUT_MS {
            return Err("Leave at least 0.2 seconds after trimming and cutting.");
        }
        Ok(Self {
            start,
            end,
            unbounded,
            kept,
        })
    }
}

pub fn compute_kept_intervals_rel(
    start_ms: i64,
    end: i64,
    cuts: &[TimeRangeMs],
) -> Vec<(i64, i64)> {
    let start = start_ms.max(0);
    if end <= start {
        return Vec::new();
    }
    let mut sorted: Vec<_> = cuts
        .iter()
        .map(|r| (r.start_ms.max(start), r.end_ms.min(end)))
        .filter(|(a, b)| a < b)
        .collect();
    sorted.sort_unstable();
    let mut kept = Vec::new();
    let mut cursor = start;
    for (a, b) in sorted {
        if cursor < a {
            kept.push((cursor - start, a - start));
        }
        cursor = cursor.max(b);
    }
    if cursor < end {
        kept.push((cursor - start, end - start));
    }
    kept
}

/// A partly removed cue may only keep words whose entire timed interval
/// survived. Untimed or stale words cannot establish what the cut removed.
pub fn remap_captions(
    segments: &[CaptionSegment],
    trim_start: i64,
    kept_rel: &[(i64, i64)],
    output_limit: i64,
) -> Vec<CaptionSegment> {
    let mut out = Vec::new();
    for seg in segments {
        if seg.end_ms <= seg.start_ms || seg.text.trim().is_empty() {
            continue;
        }
        let text_matches = seg
            .words
            .iter()
            .flat_map(|w| w.text.chars())
            .filter(|c| !c.is_whitespace())
            .eq(seg.text.chars().filter(|c| !c.is_whitespace()));
        let mut prior = 0i64;
        for &(a, b) in kept_rel {
            if a >= b || prior >= output_limit {
                continue;
            }
            let start = trim_start.max(0).saturating_add(a);
            let end = trim_start
                .max(0)
                .saturating_add(b)
                .min(start.saturating_add(output_limit.saturating_sub(prior)));
            let from = seg.start_ms.max(start);
            let to = seg.end_ms.min(end);
            let map = |time: i64| prior.saturating_add(time.saturating_sub(start));
            if from < to {
                let whole = from == seg.start_ms && to == seg.end_ms;
                let words: Vec<_> = seg
                    .words
                    .iter()
                    .filter(|w| {
                        text_matches
                            && w.start_ms >= from
                            && w.end_ms <= to
                            && w.start_ms < w.end_ms
                            && !w.text.trim().is_empty()
                    })
                    .map(|w| CaptionWord {
                        text: w.text.clone(),
                        start_ms: map(w.start_ms),
                        end_ms: map(w.end_ms),
                    })
                    .collect();
                if whole || !words.is_empty() {
                    let text = if whole {
                        seg.text.clone()
                    } else {
                        words
                            .iter()
                            .map(|w| w.text.trim())
                            .collect::<Vec<_>>()
                            .join(" ")
                    };
                    out.push(CaptionSegment {
                        id: 0,
                        start_ms: map(from),
                        end_ms: map(to),
                        text,
                        words,
                    });
                }
            }
            prior = prior.saturating_add(b.saturating_sub(a));
        }
    }
    out.sort_by_key(|s| (s.start_ms, s.end_ms));
    for (i, seg) in out.iter_mut().enumerate() {
        seg.id = (i + 1) as u32;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TrackEditSettings;
    fn range(start_ms: i64, end_ms: i64) -> TimeRangeMs {
        TimeRangeMs { start_ms, end_ms }
    }

    #[test]
    fn never_restores_removed_time_or_discards_excess_ranges() {
        for cuts in [
            vec![range(0, 2500)],
            vec![range(0, 1300), range(900, 2000)],
            vec![range(50, 2000)],
            vec![range(1000, 2000); 65],
        ] {
            let edit = ClipEditPayload {
                middle_cuts: cuts,
                ..Default::default()
            };
            assert!(EditTimeline::new(&edit, 2000).is_err());
        }
        let edit = ClipEditPayload {
            tracks: vec![TrackEditSettings {
                spot_mutes: vec![range(100, 200); 65],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(EditTimeline::new(&edit, 2000).is_err());
        assert_eq!(
            compute_kept_intervals_rel(0, 2000, &[range(0, 2100)]),
            Vec::<(i64, i64)>::new()
        );
        assert_eq!(compute_kept_intervals_rel(0, 50, &[]), vec![(0, 50)]);
        assert_eq!(
            compute_kept_intervals_rel(20, 1000, &[range(300, 700), range(100, 320)]),
            vec![(0, 80), (680, 980)]
        );
    }

    #[test]
    fn partial_cues_drop_untimed_stale_and_boundary_words() {
        let mut seg = CaptionSegment {
            id: 1,
            start_ms: 0,
            end_ms: 3000,
            text: "left SECRET right".into(),
            words: Vec::new(),
        };
        let remap = |s: &CaptionSegment| {
            remap_captions(std::slice::from_ref(s), 0, &[(0, 1000), (2000, 3000)], 3000)
        };
        assert!(remap(&seg).is_empty());
        seg.words = vec![
            CaptionWord {
                text: "left".into(),
                start_ms: 0,
                end_ms: 800,
            },
            CaptionWord {
                text: "SECRET".into(),
                start_ms: 950,
                end_ms: 2010,
            },
            CaptionWord {
                text: "right".into(),
                start_ms: 2100,
                end_ms: 2700,
            },
        ];
        let cues = remap(&seg);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].text, "left");
        assert_eq!(cues[1].text, "right");
        assert_eq!(cues[1].words[0].start_ms, 1100);
        seg.text = "Edited without timings".into();
        assert!(remap(&seg).is_empty());
        let whole = remap_captions(&[seg], 0, &[(0, 3000)], 3000);
        assert!(whole[0].words.is_empty());
        assert_eq!(whole[0].text, "Edited without timings");
    }
}
