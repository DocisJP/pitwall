use std::fmt;
use std::path::PathBuf;
use std::time::SystemTime;

use serde::Serialize;

/// What an agent is doing. `Unknown` carries why it could not be read, so a broken read shows
/// in the panel instead of passing as idle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase", tag = "state", content = "reason")]
pub enum State {
    Working,
    /// Stopped on a question only a person can answer, such as a command waiting for approval.
    Waiting,
    Idle,
    Stopped,
    Unknown(String),
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Working => f.write_str("working"),
            Self::Waiting => f.write_str("waiting"),
            Self::Idle => f.write_str("idle"),
            Self::Stopped => f.write_str("stopped"),
            Self::Unknown(_) => f.write_str("?"),
        }
    }
}

/// Where the state came from. `Screen` is the fallback that reads the pane, and the panel tags
/// it so the fallback is never silent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Files,
    Screen,
    Tmux,
}

/// Dollars spent. `estimate` is true for a Claude session, whose transcript holds an API price
/// rather than what the subscription bills.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Cost {
    pub usd: f64,
    pub estimate: bool,
}

impl fmt::Display for Cost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mark = if self.estimate { "~" } else { "" };
        write!(f, "{mark}{:.2}", self.usd)
    }
}

/// One row of the panel and of `pitwall status`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AgentState {
    pub name: String,
    /// The kind's name, or its table's for a kind with named tables.
    pub kind: String,
    #[serde(flatten)]
    pub state: State,
    pub source: Source,
    /// The label, else what the kind reads as the current piece of work.
    pub on: Option<String>,
    pub last: Option<String>,
    pub cost: Option<Cost>,
    /// All the tokens of the conversation, for a kind that counts them without a price.
    pub tokens: Option<u64>,
    /// The model id without its provider path, where the kind knows it.
    pub model: Option<String>,
    pub dir: Option<PathBuf>,
    pub session_id: Option<String>,
    #[serde(serialize_with = "unix_seconds")]
    pub changed: Option<SystemTime>,
    /// Something the reader wants seen: a fallback taken, a model with no price, a dead pane.
    pub note: Option<String>,
}

impl AgentState {
    /// A row for an agent with no tmux session.
    pub fn stopped(name: &str, kind: &str) -> Self {
        Self {
            name: name.into(),
            kind: kind.into(),
            state: State::Stopped,
            source: Source::Tmux,
            on: None,
            last: None,
            cost: None,
            tokens: None,
            model: None,
            dir: None,
            session_id: None,
            changed: None,
            note: None,
        }
    }
}

fn unix_seconds<S: serde::Serializer>(t: &Option<SystemTime>, s: S) -> Result<S::Ok, S::Error> {
    let secs = t
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    secs.serialize(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn cost_marks_estimates() {
        assert_eq!(
            Cost {
                usd: 4.1,
                estimate: true
            }
            .to_string(),
            "~4.10"
        );
        assert_eq!(
            Cost {
                usd: 3.666,
                estimate: false
            }
            .to_string(),
            "3.67"
        );
    }

    #[test]
    fn unknown_shows_as_a_question_mark() {
        assert_eq!(State::Unknown("no session file".into()).to_string(), "?");
        assert_eq!(State::Working.to_string(), "working");
    }

    #[test]
    fn serializes_flat_for_status_json() {
        let mut a = AgentState::stopped("E3", "claude");
        a.state = State::Unknown("transcript missing".into());
        a.changed = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(42));
        let v = serde_json::to_value(&a).unwrap();
        assert_eq!(v["name"], "E3");
        assert_eq!(v["state"], "unknown");
        assert_eq!(v["reason"], "transcript missing");
        assert_eq!(v["source"], "tmux");
        assert_eq!(v["changed"], 42);
    }
}
