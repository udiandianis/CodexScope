//! Read-only Codex diagnostics. Associate requested tiers by exact thread + turn
//! IDs; capability flags and current composer settings are never billing data.
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

#[derive(Default, Serialize, Deserialize)]
pub struct RuntimeBilling {
    #[serde(default)]
    databases: HashMap<String, Checkpoint>,
    #[serde(default)]
    turns: HashMap<String, HashMap<String, Evidence>>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Checkpoint {
    id: i64,
    ts: i64,
    ts_nanos: i64,
}

#[derive(Serialize, Deserialize)]
enum Evidence {
    Tier(String),
    // Different request tiers within a turn cannot be assigned to individual
    // token events from turn IDs alone. Do not choose the last one arbitrarily.
    Ambiguous,
}

struct Observation {
    thread: String,
    turn: String,
    tier: String,
}

impl RuntimeBilling {
    pub fn tier(&self, thread: &str, turn: &str) -> Option<&str> {
        match self.turns.get(thread)?.get(turn)? {
            Evidence::Tier(tier) => Some(tier),
            Evidence::Ambiguous => None,
        }
    }

    pub fn refresh(&mut self, home: &Path) -> bool {
        let Ok(entries) = std::fs::read_dir(home) else { return false };
        let mut dirty = false;
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else { continue };
            // Accept versioned diagnostic databases, but never WAL/SHM files or
            // unrelated account, authentication or conversation databases.
            let Some(version) = name.strip_prefix("logs_").and_then(|s| s.strip_suffix(".sqlite")) else { continue };
            if version.is_empty() || !version.bytes().all(|b| b.is_ascii_digit()) { continue; }
            let key = path.to_string_lossy().into_owned();
            let Ok((checkpoint, observations)) = read_database(&path, self.databases.get(&key)) else {
                // Busy/missing/incompatible databases are retried next refresh.
                // Retain cached evidence and do not advance a failed read.
                continue;
            };
            for observation in observations {
                let turns = self.turns.entry(observation.thread).or_default();
                use std::collections::hash_map::Entry;
                match turns.entry(observation.turn) {
                    Entry::Vacant(entry) => { entry.insert(Evidence::Tier(observation.tier)); dirty = true; }
                    Entry::Occupied(mut entry) => {
                        if matches!(entry.get(), Evidence::Tier(tier) if tier != &observation.tier) {
                            entry.insert(Evidence::Ambiguous);
                            dirty = true;
                        }
                    }
                }
            }
            if let Some(checkpoint) = checkpoint {
                if self.databases.get(&key) != Some(&checkpoint) {
                    self.databases.insert(key, checkpoint);
                    dirty = true;
                }
            }
        }
        dirty
    }
}

fn read_database(path: &Path, previous: Option<&Checkpoint>)
    -> rusqlite::Result<(Option<Checkpoint>, Vec<Observation>)>
{
    let connection = Connection::open_with_flags(path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    connection.busy_timeout(Duration::from_millis(100))?;
    connection.pragma_update(None, "query_only", true)?;
    // Use a single read snapshot, including committed WAL records. Immutable
    // mode or copying just the .sqlite file would lose recent observations.
    let transaction = connection.unchecked_transaction()?;
    let mut latest = transaction.prepare("SELECT id, ts, ts_nanos FROM logs ORDER BY id DESC LIMIT 1")?;
    let checkpoint = latest.query_map([], checkpoint_from_row)?.next().transpose()?;
    let Some(ref current) = checkpoint else { return Ok((None, Vec::new())) };
    let mut after = 0;
    if let Some(previous) = previous {
        let anchor = transaction.query_row("SELECT id, ts, ts_nanos FROM logs WHERE id = ?1",
            [previous.id], checkpoint_from_row).ok();
        if anchor.as_ref() == Some(previous) { after = previous.id; }
    }
    let mut statement = transaction.prepare(
        "SELECT thread_id, feedback_log_body FROM logs
         WHERE id > ?1 AND id <= ?2 AND target = 'feedback_tags' ORDER BY id")?;
    let mut rows = statement.query([after, current.id])?;
    let mut observations = Vec::new();
    while let Some(row) = rows.next()? {
        let thread: Option<String> = row.get(0)?;
        let body: Option<String> = row.get(1)?;
        if let (Some(thread), Some(body)) = (thread, body) {
            if let Some(observation) = parse_observation(&thread, &body) { observations.push(observation); }
        }
    }
    Ok((checkpoint, observations))
}

fn checkpoint_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Checkpoint> {
    Ok(Checkpoint { id: row.get(0)?, ts: row.get(1)?, ts_nanos: row.get(2)? })
}

fn valid_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn span_id<'a>(prefix: &'a str, key: &str) -> Option<&'a str> {
    let mut result = None;
    for (offset, _) in prefix.match_indices(key) {
        // Exclude root_turn_id, parent_turn_id and similarly named fields.
        if offset > 0 && !matches!(prefix.as_bytes()[offset - 1], b'{' | b' ' | b'\t' | b',') { continue; }
        let rest = prefix[offset + key.len()..].trim_start_matches('"');
        let length = rest.bytes().take_while(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_').count();
        let value = &rest[..length];
        if !valid_id(value) { return None; }
        if let Some(old) = result { if old != value { return None; } }
        result = Some(value);
    }
    result
}

fn parse_observation(thread: &str, body: &str) -> Option<Observation> {
    if !valid_id(thread) { return None; }
    let (tags, turn) = if body.trim_start().starts_with('{') {
        let value: Value = serde_json::from_str(body).ok()?;
        if value.get("thread_id").and_then(Value::as_str)? != thread { return None; }
        let turn = value.get("turn_id")?.as_str()?.to_owned();
        (value, turn)
    } else {
        // Codex feedback logs carry IDs in tracing spans and only the tier in
        // tags_json. Parse that explicit field, never arbitrary JSON in spans.
        let (prefix, json) = body.rsplit_once("tags_json=")?;
        if span_id(prefix, "thread_id=")? != thread { return None; }
        let turn = span_id(prefix, "turn_id=")?.to_owned();
        let mut deserializer = serde_json::Deserializer::from_str(json);
        (Value::deserialize(&mut deserializer).ok()?, turn)
    };
    if !valid_id(&turn) { return None; }
    let tier = tags.get("service_tier")?.as_str()?.trim();
    if tier.is_empty() || tier.len() > 64 || !tier.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        return None;
    }
    Some(Observation { thread: thread.to_owned(), turn, tier: crate::billing::normalize_tier(tier) })
}
