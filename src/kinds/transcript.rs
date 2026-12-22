//! Claude Code transcripts (`projects/<cwd>/<sessionId>.jsonl`): the last message, the first
//! prompt and an API-price cost estimate. These are Claude Code internals, not an API, so every
//! field read here is pinned by a fixture test.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::tail;

/// How far back the last message is looked for. A long tool run can push it back, but not past
/// this.
const LAST_WINDOW: u64 = 8 * 1024 * 1024;
/// How far in the first prompt is looked for.
const FIRST_WINDOW: u64 = 2 * 1024 * 1024;
/// The longest last message kept, for the detail pane.
const LAST_MAX_CHARS: usize = 4000;
/// The longest record parsed. Longer ones (a pasted image, a huge tool result) are skipped
/// unread: the text and cost read here never need one, and a hostile file could be one line.
const MAX_LINE: usize = 1024 * 1024;
/// Claude Code's session ids are UUIDs; this is wider, but holds nothing a path could use.
const MAX_SESSION_ID: usize = 64;

/// `[A-Za-z0-9-]{1,64}`, checked before the id becomes part of a path: the session file that
/// holds it is written by another program and could say `../../x`.
pub fn check_session_id(id: &str) -> Result<()> {
    ensure!(
        (1..=MAX_SESSION_ID).contains(&id.len())
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "session id {:?} is not one Claude Code makes",
        crate::display::display_safe(&cut(id, MAX_SESSION_ID), false)
    );
    Ok(())
}

/// The fields of a transcript record that are read, and nothing else: the rest of a record is
/// skipped by the parser, never built. A record whose read fields have the wrong type is not
/// one Claude Code wrote and is skipped whole.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    is_sidechain: bool,
    #[serde(default)]
    is_meta: bool,
    origin: Option<Origin>,
    message: Option<Message>,
}

impl Record {
    fn is(&self, kind: &str) -> bool {
        self.kind.as_deref() == Some(kind)
    }
}

#[derive(Debug, Default, Deserialize)]
struct Origin {
    kind: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Message {
    id: Option<String>,
    model: Option<String>,
    content: Option<Content>,
    usage: Option<Usage>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Content {
    Text(String),
    Blocks(Vec<Block>),
}

#[derive(Debug, Deserialize)]
struct Block {
    #[serde(rename = "type")]
    kind: Option<String>,
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Usage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_creation: Option<CacheCreation>,
}

#[derive(Debug, Deserialize)]
struct CacheCreation {
    ephemeral_5m_input_tokens: Option<u64>,
    ephemeral_1h_input_tokens: Option<u64>,
}

/// One line as a record, or `None` when it is over [`MAX_LINE`] or is not one.
fn parse(line: &[u8]) -> Option<Record> {
    if line.len() > MAX_LINE {
        return None;
    }
    serde_json::from_slice(line).ok()
}

/// Dollars per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    pub cache_write_5m: f64,
    pub cache_write_1h: f64,
    pub cache_read: f64,
}

/// Anthropic API list prices, from the claude-api reference cached 2026-11-03; the 5.6 models are
/// from <https://platform.claude.com/docs/en/about-claude/pricing>, read 2026-12-22. Cache writes
/// are 1.25x input for 5 minutes and 2x for an hour. Haiku 5.5's cache read is not listed in the
/// reference and is taken as the usual 0.1x. Override them in the config when they change.
pub fn default_prices() -> BTreeMap<String, Price> {
    let p = |input: f64, output: f64, cache_read: f64| Price {
        input,
        output,
        cache_write_5m: input * 1.25,
        cache_write_1h: input * 2.0,
        cache_read,
    };
    BTreeMap::from([
        ("claude-fable-5-2".into(), p(8.0, 40.0, 0.20)),
        ("claude-opus-5-6".into(), p(4.0, 20.0, 0.20)),
        ("claude-opus-5-5".into(), p(4.0, 20.0, 0.20)),
        ("claude-sonnet-5-6".into(), p(2.0, 10.0, 0.10)),
        ("claude-sonnet-5-5".into(), p(2.0, 10.0, 0.10)),
        ("claude-haiku-5-5".into(), p(0.10, 0.50, 0.01)),
    ])
}

/// Where a session's transcript is. Claude Code names the folder after the working directory
/// with every character that is not a letter or digit turned into `-`. If that guess misses,
/// the session id is looked for in every project folder, so a naming change costs a scan, not a
/// missing row.
pub fn transcript_path(config_dir: &Path, cwd: &str, session_id: &str) -> Result<PathBuf> {
    check_session_id(session_id)?;
    let projects = config_dir.join("projects");
    let file = format!("{session_id}.jsonl");
    let encoded: String = cwd
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let guess = projects.join(encoded).join(&file);
    if guess.is_file() {
        return Ok(guess);
    }
    let entries =
        std::fs::read_dir(&projects).with_context(|| format!("listing {}", projects.display()))?;
    for entry in entries {
        let candidate = entry?.path().join(&file);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    anyhow::bail!("no transcript {file} under {}", projects.display())
}

/// The transcripts of the subagents a session started, which it pays for too.
pub fn subagent_paths(transcript: &Path) -> Vec<PathBuf> {
    let dir = transcript.with_extension("").join("subagents");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    out.sort();
    out
}

/// The text of the last assistant message that has any, cut to a size the panel can show.
pub fn last_message(path: &Path) -> Result<Option<String>> {
    let mut found = None;
    tail::rev_lines(path, LAST_WINDOW, |line| {
        let Some(record) = parse(line.as_bytes()) else {
            return ControlFlow::Continue(());
        };
        match assistant_text(&record) {
            Some(text) => {
                found = Some(cut(&text, LAST_MAX_CHARS));
                ControlFlow::Break(())
            }
            None => ControlFlow::Continue(()),
        }
    })
    .with_context(|| format!("reading {}", path.display()))?;
    Ok(found)
}

/// The first line of the first real prompt in the file. A `/clear` starts a new file, so this
/// is the first prompt since the last clear. A manager's cross-session brief counts, with its
/// wrapper taken off. Tool results, hook output, slash commands, system notes and subagent
/// reports do not.
pub fn first_prompt(path: &Path) -> Result<Option<String>> {
    let mut found = None;
    tail::lines(path, FIRST_WINDOW, |line| {
        let Some(record) = parse(line.as_bytes()) else {
            return ControlFlow::Continue(());
        };
        match prompt_text(&record).and_then(|t| first_line(&t)) {
            Some(text) => {
                found = Some(text);
                ControlFlow::Break(())
            }
            None => ControlFlow::Continue(()),
        }
    })
    .with_context(|| format!("reading {}", path.display()))?;
    Ok(found)
}

fn assistant_text(record: &Record) -> Option<String> {
    if !record.is("assistant") || record.is_sidechain {
        return None;
    }
    let text = text_blocks(record.message.as_ref()?.content.as_ref()?);
    (!text.trim().is_empty()).then_some(text)
}

fn prompt_text(record: &Record) -> Option<String> {
    if !record.is("user") || record.is_sidechain {
        return None;
    }
    let content = record.message.as_ref()?.content.as_ref()?;
    let text = match content {
        Content::Text(s) => s.clone(),
        Content::Blocks(_) => text_blocks(content),
    };
    if let Some(origin) = &record.origin {
        return match origin.kind.as_deref() {
            Some("peer") => unwrap_cross_session(&text),
            _ => None,
        };
    }
    if record.is_meta {
        return None;
    }
    // Slash commands, command output, hook and system notes all arrive as tags.
    if text.trim_start().starts_with('<') {
        return None;
    }
    Some(text)
}

/// The body of a `<cross-session-message ...>` wrapper. Subagent reports use another tag and
/// are not prompts.
fn unwrap_cross_session(text: &str) -> Option<String> {
    let start = text.find("<cross-session-message")?;
    let body_start = start + text[start..].find('>')? + 1;
    let body = &text[body_start..];
    let end = body.find("</cross-session-message>").unwrap_or(body.len());
    Some(body[..end].to_string())
}

fn text_blocks(content: &Content) -> String {
    let Content::Blocks(blocks) = content else {
        return String::new();
    };
    blocks
        .iter()
        .filter(|b| b.kind.as_deref() == Some("text"))
        .filter_map(|b| b.text.as_deref())
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn first_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_string)
}

pub fn cut(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text.to_string(),
    }
}

/// A running cost over one transcript, read from where the last read stopped. Claude Code
/// writes one record per content block and repeats the message's usage on each, so a message
/// is counted once, by its id.
#[derive(Debug, Default)]
pub struct CostTally {
    offset: u64,
    seen: HashSet<String>,
    pub usd: f64,
    /// Models in the file with no price, whose tokens are not in `usd`.
    pub unpriced: BTreeSet<String>,
    /// The model of the newest assistant message: the one the session answers with now.
    pub last_model: Option<String>,
    /// `offset` is inside a line over [`MAX_LINE`], whose rest is passed over unread.
    skipping: bool,
}

impl CostTally {
    /// Reads the records added since the last call. A file that shrank was replaced, so it is
    /// counted again from the start.
    pub fn update(&mut self, path: &Path, prices: &BTreeMap<String, Price>) -> Result<()> {
        let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let len = file.metadata()?.len();
        if len < self.offset {
            *self = Self::default();
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut reader = BufReader::new(file);
        let mut buf = Vec::new();
        loop {
            if self.skipping {
                let (n, ended) = skip_line(&mut reader)?;
                self.offset += n;
                if !ended {
                    break;
                }
                self.skipping = false;
            }
            buf.clear();
            let n = (&mut reader)
                .take(MAX_LINE as u64 + 1)
                .read_until(b'\n', &mut buf)?;
            if buf.last() == Some(&b'\n') {
                self.offset += n as u64;
                if let Some(record) = parse(&buf[..n - 1]) {
                    self.add(&record, prices);
                }
            } else if n > MAX_LINE {
                // Over the cap with no end in sight: pass over the rest, here or next time.
                self.offset += n as u64;
                self.skipping = true;
            } else {
                // Nothing more, or a line with no newline yet: it is read next time.
                break;
            }
        }
        Ok(())
    }

    fn add(&mut self, record: &Record, prices: &BTreeMap<String, Price>) {
        let Some(message) = record.message.as_ref().filter(|_| record.is("assistant")) else {
            return;
        };
        let (Some(id), Some(model)) = (&message.id, &message.model) else {
            return;
        };
        if !self.seen.insert(id.clone()) {
            return;
        }
        // Claude Code writes `<synthetic>` for messages it makes up itself (an interrupt, an
        // API error); they say nothing about the model in use.
        if !model.starts_with('<') {
            self.last_model = Some(model.clone());
        }
        match prices.get(model) {
            Some(price) => self.usd += message.usage.as_ref().map_or(0.0, |u| usage_cost(u, price)),
            None => {
                self.unpriced.insert(model.clone());
            }
        }
    }
}

/// Consumes up to and including the next newline without keeping it. Returns the bytes
/// consumed and whether the newline was reached.
fn skip_line(reader: &mut impl BufRead) -> std::io::Result<(u64, bool)> {
    let mut consumed = 0;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            return Ok((consumed, false));
        }
        if let Some(i) = chunk.iter().position(|&b| b == b'\n') {
            reader.consume(i + 1);
            return Ok((consumed + i as u64 + 1, true));
        }
        let n = chunk.len();
        reader.consume(n);
        consumed += n as u64;
    }
}

fn usage_cost(usage: &Usage, price: &Price) -> f64 {
    let n = |v: Option<u64>| v.unwrap_or(0) as f64;
    let (write_5m, write_1h) = match &usage.cache_creation {
        Some(split) => (
            n(split.ephemeral_5m_input_tokens),
            n(split.ephemeral_1h_input_tokens),
        ),
        None => (n(usage.cache_creation_input_tokens), 0.0),
    };
    (n(usage.input_tokens) * price.input
        + n(usage.output_tokens) * price.output
        + n(usage.cache_read_input_tokens) * price.cache_read
        + write_5m * price.cache_write_5m
        + write_1h * price.cache_write_1h)
        / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/claude")
            .join(name)
    }

    fn transcript() -> PathBuf {
        fixture("projects/-home-test-work/11111111-aaaa-4bbb-8ccc-000000000001.jsonl")
    }

    #[test]
    fn finds_the_transcript_by_the_cwd_folder() {
        let p = transcript_path(
            &fixture(""),
            "/home/test/work",
            "11111111-aaaa-4bbb-8ccc-000000000001",
        )
        .unwrap();
        assert_eq!(p, transcript());
    }

    #[test]
    fn finds_the_transcript_when_the_folder_name_differs() {
        let p = transcript_path(
            &fixture(""),
            "/somewhere/else",
            "11111111-aaaa-4bbb-8ccc-000000000001",
        )
        .unwrap();
        assert_eq!(p, transcript());
    }

    #[test]
    fn a_missing_transcript_is_an_error() {
        assert!(transcript_path(&fixture(""), "/home/test/work", "nope").is_err());
    }

    #[test]
    fn last_message_skips_tool_calls_and_subagents() {
        let last = last_message(&transcript()).unwrap().unwrap();
        assert_eq!(last, "Plan written to PLAN.md.\nThree questions are open.");
    }

    #[test]
    fn first_prompt_unwraps_the_managers_brief() {
        let first = first_prompt(&transcript()).unwrap();
        assert_eq!(
            first.as_deref(),
            Some("Brief for E9: plan the widget sweep. Plan only.")
        );
    }

    #[test]
    fn first_prompt_after_a_clear_skips_the_command_and_takes_a_typed_prompt() {
        let first = first_prompt(&fixture(
            "projects/-home-test-work/11111111-aaaa-4bbb-8ccc-000000000002.jsonl",
        ))
        .unwrap();
        assert_eq!(first.as_deref(), Some("Fix the flaky retry test"));
    }

    #[test]
    fn cost_counts_each_message_once_and_includes_cache() {
        let mut tally = CostTally::default();
        tally.update(&transcript(), &default_prices()).unwrap();
        // msg_1 (two records, counted once): 1000 in, 100 out, 2000 5m write, 0 read on Opus.
        // msg_2: 10 in, 50 out, 5000 read. The sidechain record has its own id and counts.
        // msg_3 is a model with no price.
        let opus = default_prices()["claude-opus-5-5"];
        let expected = (1000.0 * opus.input + 100.0 * opus.output + 2000.0 * opus.cache_write_5m)
            / 1e6
            + (10.0 * opus.input + 50.0 * opus.output + 5000.0 * opus.cache_read) / 1e6
            + (5.0 * opus.input + 5.0 * opus.output + 300.0 * opus.cache_write_1h) / 1e6;
        assert!(
            (tally.usd - expected).abs() < 1e-12,
            "{} vs {expected}",
            tally.usd
        );
        assert_eq!(
            tally.unpriced,
            BTreeSet::from(["claude-unknown-9".to_string()])
        );
    }

    #[test]
    fn last_model_is_the_newest_real_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let line = |id: &str, model: &str| {
            format!(r#"{{"type":"assistant","message":{{"id":"{id}","model":"{model}"}}}}"#) + "\n"
        };
        let content = line("a", "claude-opus-5-5")
            + &line("b", "claude-sonnet-5-5")
            + &line("c", "<synthetic>");
        std::fs::write(&path, content).unwrap();
        let mut tally = CostTally::default();
        tally.update(&path, &default_prices()).unwrap();
        assert_eq!(tally.last_model.as_deref(), Some("claude-sonnet-5-5"));
    }

    #[test]
    fn cost_reads_only_what_was_added() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let line = |id: &str| {
            format!(
                r#"{{"type":"assistant","message":{{"id":"{id}","model":"claude-opus-5-5","usage":{{"output_tokens":1000000}}}}}}"#
            ) + "\n"
        };
        std::fs::write(&path, line("a")).unwrap();
        let mut tally = CostTally::default();
        let prices = default_prices();
        tally.update(&path, &prices).unwrap();
        assert!((tally.usd - 20.0).abs() < 1e-9);

        // A half-written record is not counted until its newline arrives.
        let half = line("b");
        let mut content = line("a") + &half[..10];
        std::fs::write(&path, &content).unwrap();
        tally.update(&path, &prices).unwrap();
        assert!((tally.usd - 20.0).abs() < 1e-9);

        content = line("a") + &half;
        std::fs::write(&path, &content).unwrap();
        tally.update(&path, &prices).unwrap();
        assert!((tally.usd - 40.0).abs() < 1e-9);

        // A replaced, shorter file is counted from the start.
        std::fs::write(&path, line("c")).unwrap();
        tally.update(&path, &prices).unwrap();
        assert!((tally.usd - 20.0).abs() < 1e-9);
    }

    #[test]
    fn subagent_transcripts_are_found() {
        let subs = subagent_paths(&transcript());
        assert_eq!(subs.len(), 1);
        assert!(subs[0].ends_with("subagents/agent-1.jsonl"));
    }

    #[test]
    fn cut_marks_what_it_drops() {
        assert_eq!(cut("héllo", 3), "hél…");
        assert_eq!(cut("hi", 3), "hi");
    }

    #[test]
    fn a_session_id_must_be_safe_in_a_path() {
        for ok in ["11111111-aaaa-4bbb-8ccc-000000000001", "a", &"A".repeat(64)] {
            assert!(check_session_id(ok).is_ok(), "{ok:?}");
        }
        for bad in [
            "",
            "../../x",
            "/etc/passwd",
            "a/b",
            "a.b",
            "a b",
            "$(id)",
            "x\x1b[201~",
            "\u{9b}",
            "é",
            &"a".repeat(65),
        ] {
            let e = check_session_id(bad).unwrap_err().to_string();
            assert!(!e.contains('\x1b') && !e.contains('\u{9b}'), "{e:?}");
        }
    }

    #[test]
    fn a_session_id_never_reaches_a_file_outside_projects() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("projects/-w")).unwrap();
        std::fs::write(dir.path().join("planted.jsonl"), "").unwrap();
        // `projects/-w/../../planted.jsonl` exists: only the id check stops it.
        let e = transcript_path(dir.path(), "/w", "../../planted").unwrap_err();
        assert!(format!("{e:#}").contains("session id"), "{e:#}");
    }

    fn assistant(text: &str) -> String {
        serde_json::json!({
            "type": "assistant",
            "message": {"content": [{"type": "text", "text": text}]},
        })
        .to_string()
            + "\n"
    }

    fn write(content: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, content).unwrap();
        (dir, path)
    }

    #[test]
    fn a_line_over_the_cap_is_skipped() {
        let big = assistant(&"x".repeat(MAX_LINE));
        let (_dir, path) = write(&(assistant("small") + &big));
        assert_eq!(last_message(&path).unwrap().as_deref(), Some("small"));

        let prompt = |text: &str| {
            serde_json::json!({"type": "user", "message": {"content": text}}).to_string() + "\n"
        };
        let big = prompt(&"y".repeat(MAX_LINE));
        assert!(big.len() as u64 <= FIRST_WINDOW);
        let (_dir, path) = write(&(big + &prompt("typed")));
        assert_eq!(first_prompt(&path).unwrap().as_deref(), Some("typed"));
    }

    #[test]
    fn a_record_with_a_read_field_of_the_wrong_type_is_skipped() {
        let odd = r#"{"type":"assistant","isSidechain":"no","message":{"content":[{"type":"text","text":"odd"}]}}"#;
        let (_dir, path) = write(&(assistant("good") + odd + "\n"));
        assert_eq!(last_message(&path).unwrap().as_deref(), Some("good"));
    }

    #[test]
    fn cost_skips_a_line_over_the_cap_even_while_it_is_written() {
        let line = |id: &str, pad: usize| {
            serde_json::json!({
                "type": "assistant",
                "pad": "p".repeat(pad),
                "message": {"id": id, "model": "claude-opus-5-5",
                            "usage": {"output_tokens": 1_000_000}},
            })
            .to_string()
                + "\n"
        };
        let prices = default_prices();
        let big = line("big", MAX_LINE);
        let (_dir, path) = write(&(line("a", 0) + &big[..MAX_LINE + 10]));
        let mut tally = CostTally::default();
        tally.update(&path, &prices).unwrap();
        assert!((tally.usd - 20.0).abs() < 1e-9, "{}", tally.usd);

        // The rest of the big line arrives, then one more record.
        std::fs::write(&path, line("a", 0) + &big + &line("b", 0)).unwrap();
        tally.update(&path, &prices).unwrap();
        assert!((tally.usd - 40.0).abs() < 1e-9, "{}", tally.usd);
        assert!(!tally.seen.contains("big"));
    }
}
