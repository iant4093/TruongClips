//! Command definitions are shared by shortcut registration, offline speech and the settings test.
//! Parsing never touches the recorder or executes an action.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    #[default]
    Replay,
    Undo,
    Bookmark,
    Start,
    Stop,
    Mute,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct Command {
    pub name: String,
    pub enabled: bool,
    pub phrases: Vec<String>,
    pub shortcut: String,
    pub action: Action,
    pub before_secs: u32,
    pub after_secs: u32,
    pub offset_secs: u32,
    pub favorite: bool,
    pub collection_id: Option<String>,
}

impl Default for Command {
    fn default() -> Self {
        Self {
            name: String::new(),
            enabled: true,
            phrases: Vec::new(),
            shortcut: String::new(),
            action: Action::Replay,
            before_secs: 30,
            after_secs: 0,
            offset_secs: 0,
            favorite: false,
            collection_id: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Matched {
    DefaultReplay,
    Custom {
        index: usize,
        seconds: Option<u32>,
        offset: bool,
    },
    // An explicit correction in the same utterance never undoes an earlier clip.
    Discard,
}

// Match the units Whisper may write as words, digits or compact forms.
// Only normalize numbers next to a time unit. Names like "Ace one" are
// ordinary phrases, and must not change meaning when a command is added.
pub fn words(text: &str) -> Vec<String> {
    let mut tokens = Vec::<String>::new();
    for word in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
    {
        let word = word.to_lowercase();
        let digits = word.bytes().take_while(u8::is_ascii_digit).count();
        let (prefix, suffix) = word.split_at(digits);
        if !matches!(
            suffix,
            "second"
                | "seconds"
                | "sec"
                | "secs"
                | "s"
                | "minute"
                | "minutes"
                | "min"
                | "mins"
                | "m"
        ) {
            tokens.push(word);
            continue;
        }
        if !prefix.is_empty() {
            tokens.push(prefix.into());
        }
        tokens.push(suffix.into());
        let len = tokens.len();
        for size in [3, 2] {
            if len >= size {
                if let Some(seconds) = duration(&tokens[len - size..]) {
                    tokens.truncate(len - size);
                    tokens.push(seconds.to_string());
                    tokens.push("seconds".into());
                    break;
                }
            }
        }
    }
    tokens
}

impl Command {
    /// Identifies the definition used by a queued OS event across a settings reload.
    pub fn binding_id(&self) -> u64 {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut h = DefaultHasher::new();
        self.hash(&mut h);
        h.finish()
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty()
            || self.name.len() > 128
            || self.name.chars().any(char::is_control)
        {
            return Err("Give each command a short name.".into());
        }
        if self.phrases.len() > 12 || (self.shortcut.trim().is_empty() && self.phrases.is_empty()) {
            return Err(format!(
                "{} needs a shortcut or up to 12 phrases.",
                self.name
            ));
        }
        if self.before_secs == 0
            || self.before_secs > 3600
            || self.after_secs > 30
            || self.offset_secs > 3600
            || self.collection_id.as_ref().is_some_and(|s| s.len() > 128)
        {
            return Err(format!(
                "Check the capture window or collection for {}.",
                self.name
            ));
        }
        for phrase in &self.phrases {
            let tokens = words(phrase);
            if phrase.len() > 128 || tokens.is_empty() || phrase.chars().any(char::is_control) {
                return Err("Use a spoken phrase up to 128 bytes.".into());
            }
            if phrase.contains(['{', '}']) {
                let is_offset = phrase.contains("{offset}");
                let marker = if is_offset { "{offset}" } else { "{duration}" };
                let rest = phrase.replacen(marker, "", 1);
                if self.action != Action::Replay
                    || !phrase.contains(marker)
                    || rest.contains(['{', '}'])
                    || words(&rest).is_empty()
                    || !phrase.split_whitespace().any(|s| s == marker)
                {
                    return Err(
                        "Replay phrases can use one {duration} or {offset} surrounded by spaces."
                            .into(),
                    );
                }
            }
        }
        Ok(())
    }
    pub fn window(&self, seconds: Option<u32>, offset: bool) -> (u32, u32, u32) {
        if offset {
            (
                self.before_secs,
                self.after_secs,
                seconds.unwrap_or(self.offset_secs),
            )
        } else {
            (
                seconds.unwrap_or(self.before_secs),
                self.after_secs,
                self.offset_secs,
            )
        }
    }
}

fn duration(tokens: &[String]) -> Option<u32> {
    let (unit, num) = tokens.split_last()?;
    let multiplier = match unit.as_str() {
        "second" | "seconds" | "sec" | "secs" | "s" => 1,
        "minute" | "minutes" | "min" | "mins" | "m" => 60,
        _ => return None,
    };
    let value = |s: &str| -> Option<u32> {
        match s {
            "a" | "an" => Some(1),
            "twenty" => Some(20),
            "thirty" => Some(30),
            "forty" => Some(40),
            "fifty" => Some(50),
            "sixty" => Some(60),
            "seventy" => Some(70),
            "eighty" => Some(80),
            "ninety" => Some(90),
            _ => s.parse().ok().or_else(|| {
                [
                    "zero",
                    "one",
                    "two",
                    "three",
                    "four",
                    "five",
                    "six",
                    "seven",
                    "eight",
                    "nine",
                    "ten",
                    "eleven",
                    "twelve",
                    "thirteen",
                    "fourteen",
                    "fifteen",
                    "sixteen",
                    "seventeen",
                    "eighteen",
                    "nineteen",
                ]
                .iter()
                .position(|v| *v == s)
                .map(|n| n as u32)
            }),
        }
    };
    let n = match num {
        [n] => value(n)?,
        [tens, ones] if !tens.starts_with(|c: char| c.is_ascii_digit()) => {
            let (t, o) = (value(tens)?, value(ones)?);
            if !(20..=90).contains(&t) || t % 10 != 0 || !(1..=9).contains(&o) {
                return None;
            }
            t + o
        }
        _ => return None,
    }
    .checked_mul(multiplier)?;
    (1..=3600).contains(&n).then_some(n)
}

#[derive(Clone)]
struct Rule {
    tokens: Vec<String>,
    slot: Option<usize>,
    offset: bool,
    index: usize,
    action: Action,
}

fn is_combining_mark(ch: char) -> bool {
    matches!(
        ch,
        '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE20}'..='\u{FE2F}'
    )
}

/// Word boundaries for conversational replay requests. Keep apostrophes and
/// intra-word hyphens intact so "clip that's" and "un-clip that" cannot match.
pub fn wake_words(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = input.chars().collect();
    for (idx, &ch) in chars.iter().enumerate() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                current.push(lc);
            }
        } else if is_combining_mark(ch) && !current.is_empty() {
            current.push(ch);
        } else if matches!(ch, '\'' | '\u{2019}' | '-')
            && !current.is_empty()
            && chars
                .get(idx + 1)
                .is_some_and(|next| next.is_alphanumeric())
        {
            current.push(if ch == '\u{2019}' { '\'' } else { ch });
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Only the default replay phrase can appear inside conversation. Keep the
/// preview, microphone test and live listener on the same interpretation.
/// Explicit custom commands still require a whole-utterance match.
pub fn replay_requested(input: &str, phrase: &[String]) -> bool {
    if phrase.is_empty() {
        return false;
    }
    let tokens = wake_words(input);
    // With the default prompt Whisper sometimes joins a leading "Hey"
    // to "Clip". Accept only this complete request, never similar verbs
    // ("click") or an approximation of a user's custom command.
    if phrase == ["clip", "that"] && tokens == ["heyclip", "that"] {
        return true;
    }
    tokens
        .windows(phrase.len())
        .enumerate()
        .any(|(i, candidate)| {
            if candidate != phrase {
                return false;
            }
            let before = &tokens[..i];
            let mut prior = before.iter().rev().map(String::as_str);
            let last = prior.next();
            let prev = prior.next();
            // Statements and questions about an action aren't requests. Leave
            // "could you clip that for me" and ordinary exclamations alone.
            if matches!(
                (last, prev),
                (Some("i"), _)
                    | (Some("you"), Some("did" | "didn't"))
                    | (Some("to"), Some("forgot" | "forget" | "tried"))
            ) || (last == Some("to")
                && prev == Some("going")
                && matches!(
                    prior.next(),
                    Some("you" | "he" | "she" | "they" | "we" | "i")
                ))
            {
                return false;
            }
            if matches!(
                (last, prev),
                (Some("will" | "can" | "would" | "should"), Some("i"))
            ) {
                return false;
            }
            // Look through "want (you) to" and "mean to" only when
            // checking for negation. Positive requests still match.
            let context = before.iter().rev().map(String::as_str).find(|w| {
                !(matches!(*w, "ever" | "please" | "just" | "you" | "actually" | "to")
                    || last == Some("to") && matches!(*w, "want" | "mean"))
            });
            !context.is_some_and(|w| {
                w.ends_with("n't")
                    || matches!(
                        w,
                        "not"
                            | "never"
                            | "dont"
                            | "didnt"
                            | "wont"
                            | "cannot"
                            | "cant"
                            | "shouldnt"
                            | "wouldnt"
                    )
            })
        })
}

#[derive(Clone, Default)]
pub struct Matcher {
    rules: Vec<Rule>,
    default: Vec<String>,
    replay: Vec<String>,
    pub can_undo: bool,
    pub has_follow_up: bool,
}

impl Matcher {
    pub fn new(phrase: &str, commands: &[Command]) -> Self {
        let mut m = Self {
            default: words(phrase),
            replay: wake_words(phrase),
            ..Self::default()
        };
        for (index, command) in commands.iter().enumerate().filter(|(_, c)| c.enabled) {
            for alias in &command.phrases {
                let slot = alias.find('{').map(|i| words(&alias[..i]).len());
                m.can_undo |= command.action == Action::Undo;
                m.has_follow_up |= command.action != Action::Replay;
                m.rules.push(Rule {
                    tokens: words(alias),
                    slot,
                    offset: alias.contains("{offset}"),
                    index,
                    action: command.action,
                });
            }
        }
        m
    }
    // A fixed trigger like "Clip last 15s" would also fire "Clip last
    // {duration}". Reject this ambiguity when saving settings, regardless
    // of row order, including conflicts with the user's v1 wake phrase.
    pub(crate) fn template_collision(&self) -> bool {
        self.rules
            .iter()
            .filter(|r| r.slot.is_some())
            .any(|template| {
                template.matches(&self.default).is_some()
                    || self.rules.iter().any(|fixed| {
                        fixed.slot.is_none() && template.matches(&fixed.tokens).is_some()
                    })
            })
    }

    pub fn empty(&self) -> bool {
        self.rules.is_empty()
    }
    pub fn recognize(&self, text: &str) -> Option<Matched> {
        let input = words(text);
        if input.is_empty() {
            return None;
        }
        if self.can_undo {
            for rule in self.rules.iter().filter(|r| r.action == Action::Undo) {
                if let Some(prefix) = input.strip_suffix(rule.tokens.as_slice()) {
                    if !prefix.is_empty()
                        && (prefix == self.default
                            || self
                                .rules
                                .iter()
                                .any(|r| r.action == Action::Replay && r.matches(prefix).is_some()))
                    {
                        return Some(Matched::Discard);
                    }
                }
            }
        }
        let mut found = None;
        for rule in &self.rules {
            if let Some(seconds) = rule.matches(&input) {
                let candidate = Matched::Custom {
                    index: rule.index,
                    seconds,
                    offset: rule.offset,
                };
                if found.is_some_and(|prev| prev != candidate) {
                    return None;
                }
                found = Some(candidate);
            }
        }
        // A malformed duration or a negated stop/undo must never fall through to
        // an incidental shorter phrase. Only the legacy default supports conversation.
        if found.is_none()
            && input != self.default
            && self.rules.iter().any(|r| {
                r.slot.is_some_and(|s| {
                    s > 0
                        && input.starts_with(&r.tokens[..s])
                        && input.ends_with(&r.tokens[s + 1..])
                        && input.len() > s
                })
            })
        {
            return None;
        }
        found.or_else(|| replay_requested(text, &self.replay).then_some(Matched::DefaultReplay))
    }
}

impl Rule {
    fn matches(&self, input: &[String]) -> Option<Option<u32>> {
        if let Some(i) = self.slot {
            let rest = input
                .strip_prefix(&self.tokens[..i])?
                .strip_suffix(&self.tokens[i + 1..])?;
            Some(Some(duration(rest)?))
        } else {
            (input == self.tokens).then_some(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn matcher() -> Matcher {
        let mut cmd = Command {
            name: "Recent".into(),
            phrases: vec![
                "clip last {duration}".into(),
                "clip {offset} ago".into(),
                "Clip that for {duration}".into(),
            ],
            ..Default::default()
        };
        cmd.validate().unwrap();
        let recent = cmd.clone();
        cmd.action = Action::Undo;
        cmd.phrases = vec!["Delete that".into(), "Scratch that".into()];
        Matcher::new("Clip that", &[recent, cmd])
    }
    #[test]
    fn conversational_replays_exclude_negatives_and_reports() {
        for m in [matcher(), Matcher::new("Clip that", &[])] {
            for text in [
                "Don't clip that",
                "I said don’t ever clip that!",
                "Do not clip that",
                "Did you clip that?",
                "Are you going to clip that?",
                "I clip that",
                "I can't clip that",
                "I didn't clip that",
                "Never clip that",
                "un-clip that",
                "Don't heyclip that",
                "Heyclick that",
                "Theyclip that",
                "clip that's wrong",
                "don’t you clip that",
                "I should clip that",
                "I forgot to clip that",
                "I tried to clip that already",
                "I don't want to clip that",
                "I don’t want you to clip that",
                "I didn't mean to clip that",
            ] {
                assert_eq!(m.recognize(text), None, "{text}");
            }
            for text in [
                "Please clip that",
                "Could you clip that?",
                "I want to clip that",
                "I want you to clip that",
                "I tried to clip that. Could you clip that?",
                "clip that!",
                "Oh my gosh clip that",
                "HeyClip that!",
                "did you see that? clip that!",
                "don't clip that. Actually, clip that.",
            ] {
                assert_eq!(m.recognize(text), Some(Matched::DefaultReplay), "{text}");
            }
        }
        let m = Matcher::new("Don't miss this", &[]);
        assert_eq!(m.recognize("Don't miss this"), Some(Matched::DefaultReplay));
        assert_eq!(Matcher::new("!!!", &[]).recognize("Clip that"), None);
    }

    #[test]
    fn temporal_commands() {
        let m = matcher();
        for (text, n, offset) in [
            ("Clip last two minutes!", 120, false),
            ("Clip that for 45 seconds", 45, false),
            ("Clip thirty seconds ago", 30, true),
            ("Clip 30s ago", 30, true),
            ("Clip last 1min", 60, false),
            ("Clip last twenty-five seconds.", 25, false),
        ] {
            assert_eq!(
                m.recognize(text),
                Some(Matched::Custom {
                    index: 0,
                    seconds: Some(n),
                    offset
                })
            );
        }
        for text in [
            "clip that for 0 seconds",
            "clip last 70 minutes",
            "clip last 30.5 seconds",
            "clip that for 200 hours",
            "don't delete that",
        ] {
            assert_eq!(m.recognize(text), None);
        }
        assert_eq!(m.recognize("Clip that"), Some(Matched::DefaultReplay));
    }
    #[test]
    fn equivalent_spoken_times_cannot_shadow_fixed_phrases() {
        assert_eq!(words("Save thirty seconds"), words("Save 30s."));
        assert_eq!(words("Get ninety seconds"), words("Get 90 seconds"));
        assert_eq!(words("Save two minutes"), words("Save 120s"));
        assert_ne!(words("Ace one"), words("Ace 1"));
        let custom = Command {
            phrases: vec!["Get {duration}".into(), "Get thirty seconds".into()],
            ..Default::default()
        };
        let rules = Matcher::new("Clip that", std::slice::from_ref(&custom));
        assert!(rules.template_collision());
        assert_eq!(rules.recognize("Get 30s"), None);
        let mut fixed = custom;
        fixed.phrases.remove(0);
        assert!(matches!(
            Matcher::new("Clip that", &[fixed]).recognize("Get 30s"),
            Some(Matched::Custom { index: 0, .. })
        ));
    }
    #[test]
    fn corrections_do_not_hit_previous_save() {
        let m = matcher();
        assert_eq!(
            m.recognize("Clip that. Scratch that!"),
            Some(Matched::Discard)
        );
        assert_eq!(
            m.recognize("Clip last 30 seconds, delete that"),
            Some(Matched::Discard)
        );
        assert_eq!(
            m.recognize("Delete that"),
            Some(Matched::Custom {
                index: 1,
                seconds: None,
                offset: false
            })
        );
    }
}
