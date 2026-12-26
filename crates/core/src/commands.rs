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

pub fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect()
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
        "minute" | "minutes" | "min" | "mins" => 60,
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
        [tens, ones] => {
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

#[derive(Clone, Default)]
pub struct Matcher {
    rules: Vec<Rule>,
    default: Vec<String>,
    pub can_undo: bool,
    pub has_follow_up: bool,
}

impl Matcher {
    pub fn new(phrase: &str, commands: &[Command]) -> Self {
        let mut m = Self {
            default: words(phrase),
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
        found.or_else(|| {
            (!self.default.is_empty()
                && input.windows(self.default.len()).any(|w| w == self.default))
            .then_some(Matched::DefaultReplay)
        })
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
    fn temporal_commands() {
        let m = matcher();
        for (text, n, offset) in [
            ("Clip last two minutes!", 120, false),
            ("Clip that for 45 seconds", 45, false),
            ("Clip thirty seconds ago", 30, true),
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
            "clip that for 200 hours",
            "don't delete that",
        ] {
            assert_eq!(m.recognize(text), None);
        }
        assert_eq!(m.recognize("Clip that"), Some(Matched::DefaultReplay));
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
