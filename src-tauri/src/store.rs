// Incremental Codex event store.
//
// Codex writes local rollout JSONL files under ~/.codex/sessions and
// ~/.codex/archived_sessions. We ingest only the appended bytes of those files,
// convert token_count events and tool-call response items into compact RawEvents,
// and persist that compact event stream in the app cache.
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct RateLimitWindowEvent {
    pub used_percent: f64,
    pub window_minutes: u64,
    pub resets_at: i64,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct RateLimitEvent {
    pub limit_id: String,
    pub plan_type: String,
    pub primary: Option<RateLimitWindowEvent>,
    pub secondary: Option<RateLimitWindowEvent>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct RawEvent {
    pub ts_ms: i64,
    pub session: String,
    pub model: String,
    pub in_tok: f64, // uncached input tokens
    pub cc: f64,     // cache creation tokens (Codex logs do not expose this today)
    pub cr: f64,     // cached input tokens
    pub out_tok: f64,
    pub tools: Vec<String>,
    pub id: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub effort: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub turn_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier_source: Option<crate::billing::TierSource>,
    #[serde(default)]
    pub rate_limit: Option<RateLimitEvent>,
}

#[derive(Serialize, Deserialize, Default)]
struct Manifest {
    // path -> (size, mtime_ms, byte offset already ingested)
    files: HashMap<String, (u64, i64, u64)>,
    // Remember unsuccessful repairs until that source changes; genuinely
    // model-less historical logs should not be reread every refresh.
    #[serde(default)]
    model_repairs: HashMap<String, (u64, i64)>,
    // Replay old sources once to recover speed markers without discarding
    // cached usage whose source file has since been archived or removed.
    #[serde(default)]
    billing_backfilled: HashSet<String>,
    #[serde(default)]
    turn_backfilled: HashSet<String>,
    #[serde(default)]
    runtime_billing: crate::runtime_billing::RuntimeBilling,
}

pub struct Store {
    pub events: Vec<RawEvent>,
    index: HashMap<String, usize>,
    manifest: Manifest,
    events_dirty: bool,
}

// v104 publishes the Codex-specific event schema: tool calls are stored in
// a Codex-native `tools` bucket.
const STORE_VERSION: u32 = 105;

#[derive(Clone)]
struct FileState {
    session: String,
    turn_id: String,
    model: String,
    effort: String,
    session_tier: Option<String>,
    service_tier: Option<String>,
    response_tier: Option<String>,
}

fn model_from_log(model: &str) -> String {
    let trimmed = model.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("codex") || trimmed.eq_ignore_ascii_case("unknown") {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

fn file_state_from_prefix(reader: &mut impl Read, path: &Path, offset: u64) -> std::io::Result<FileState> {
    let mut state = FileState {
        session: session_from_path(path),
        turn_id: String::new(),
        model: "unknown".to_string(),
        effort: String::new(),
        session_tier: None,
        service_tier: None,
        response_tier: None,
    };
    if offset == 0 {
        return Ok(state);
    }
    let mut buf = Vec::new();
    reader.take(offset).read_to_end(&mut buf)?;
    if buf.len() as u64 != offset {
        return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "incomplete rollout prefix"));
    }
    for line in buf.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(s) = std::str::from_utf8(line) else {
            continue;
        };
        let _ = parse_line(s, &mut state);
    }
    Ok(state)
}

fn restore_unknown_model(cached: &mut RawEvent, recovered: &RawEvent) -> bool {
    if model_from_log(&cached.model) != "unknown"
        || model_from_log(&recovered.model) == "unknown"
        || cached.ts_ms != recovered.ts_ms
        || cached.in_tok != recovered.in_tok || cached.cc != recovered.cc
        || cached.cr != recovered.cr || cached.out_tok != recovered.out_tok
        || cached.id.rsplit(':').next() != recovered.id.rsplit(':').next()
    {
        return false;
    }
    // Keep the original identity, session, usage and timestamp. Forked logs
    // can contain parent metadata, so replacing their IDs could double-count.
    cached.model = recovered.model.clone();
    cached.effort = recovered.effort.clone();
    true
}

fn file_stamp(meta: &fs::Metadata) -> (u64, i64) {
    let modified = meta.modified().ok()
        .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64).unwrap_or(0);
    (meta.len(), modified)
}

fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, data)?;
    fs::rename(&tmp, path)
}

fn codex_home() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CODEX_HOME") {
        return Some(PathBuf::from(p));
    }
    Some(dirs::home_dir()?.join(".codex"))
}

fn rollout_roots() -> Vec<PathBuf> {
    let Some(home) = codex_home() else {
        return Vec::new();
    };
    vec![home.join("sessions"), home.join("archived_sessions")]
}

pub fn antigravity_roots() -> Vec<PathBuf> {
    dirs::home_dir().map(|home| vec![
        home.join(".gemini/antigravity/brain"),
        home.join(".gemini/antigravity-cli/brain"),
    ]).unwrap_or_default()
}

pub fn matches_source(event: &RawEvent, source: &str) -> bool {
    match source {
        "codex" => !event.id.starts_with("ag:"),
        "antigravity" => event.id.starts_with("ag:"),
        _ => true,
    }
}

fn parse_antigravity_event(line: &str, session: &str, source: &str) -> Option<RawEvent> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    if value.get("type")?.as_str()? != "PLANNER_RESPONSE" { return None; }
    let step = value.get("step_index")?.as_u64()?;
    let ts_ms = DateTime::parse_from_rfc3339(value.get("created_at")?.as_str()?).ok()?.timestamp_millis();
    // Antigravity's input_tokens excludes cache reads (unlike Codex's
    // input_tokens). The output counter already includes thinking tokens.
    let input = value.get("input_tokens").and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0);
    let cached = value.get("cache_read_tokens").and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0);
    let output = value.get("output_tokens").and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0);
    let cache_write = value.get("cache_creation_tokens").or_else(|| value.get("cache_write_tokens"))
        .or_else(|| value.get("cache_creation_input_tokens"))
        .and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0);
    if input + cached + cache_write + output <= 0.0 { return None; }
    let raw_model = value.get("model")?.as_str()?;
    let model = crate::pricing::canonical_model_id(raw_model);
    let mut effort = String::new();
    for suffix in ["-low", "-medium", "-high", "-xhigh"] {
        if raw_model.ends_with(suffix) {
            effort = suffix[1..].to_string();
            break;
        }
    }
    let tools = value.get("tool_calls").and_then(|v| v.as_array()).map(|calls|
        calls.iter().filter_map(|call| call.get("name").and_then(|v| v.as_str()).map(String::from)).collect()
    ).unwrap_or_default();
    Some(RawEvent {
        ts_ms, session: format!("antigravity:{session}"), model, in_tok: input,
        cc: cache_write, cr: cached, out_tok: output, tools,
        service_tier: crate::billing::from_value(&value),
        turn_id: String::new(), service_tier_source: None,
        id: format!("ag:{session}:{step}"), source: source.to_string(), effort, rate_limit: None,
    })
}

fn cache_dir() -> Option<PathBuf> {
    let d = dirs::cache_dir()?.join("codexscope");
    let _ = fs::create_dir_all(&d);
    Some(d)
}

fn session_from_path(path: &Path) -> String {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return String::new();
    };
    if stem.len() >= 36 {
        stem[stem.len() - 36..].to_string()
    } else {
        stem.to_string()
    }
}

impl Store {
    pub fn load() -> Self {
        let mut events: Vec<RawEvent> = Vec::new();
        let mut manifest = Manifest::default();
        let mut events_dirty = true;
        if let Some(dir) = cache_dir() {
            let version_ok = fs::read_to_string(dir.join("version"))
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
                == Some(STORE_VERSION);
            if version_ok {
                let loaded_events = fs::read_to_string(dir.join("events.json"))
                    .ok()
                    .and_then(|t| serde_json::from_str::<Vec<RawEvent>>(&t).ok());
                let loaded_manifest = fs::read_to_string(dir.join("offsets.json"))
                    .ok()
                    .and_then(|t| serde_json::from_str::<Manifest>(&t).ok());
                if let (Some(e), Some(m)) = (loaded_events, loaded_manifest) {
                    events = e;
                    manifest = m;
                    events_dirty = false;
                }
            }
        }
        let index = events
            .iter()
            .enumerate()
            .filter(|(_, e)| !e.id.is_empty())
            .map(|(i, e)| (e.id.clone(), i))
            .collect();
        Store {
            events,
            index,
            manifest,
            events_dirty,
        }
    }

    pub fn save(&self) {
        if let Some(dir) = cache_dir() {
            // Diagnostic cursors advance even when only unrelated Codex logs
            // were written. Do not rewrite the large token cache for that.
            if self.events_dirty {
                let Ok(t) = serde_json::to_string(&self.events) else { return };
                // Never persist a completed backfill/cursor ahead of the
                // corresponding usage metadata if writing the cache failed.
                if write_atomic(&dir.join("events.json"), t.as_bytes()).is_err() { return; }
            }
            if let Ok(t) = serde_json::to_string(&self.manifest) {
                let _ = write_atomic(&dir.join("offsets.json"), t.as_bytes());
            }
            let _ = write_atomic(&dir.join("version"), STORE_VERSION.to_string().as_bytes());
        }
    }

    fn rebuild_index(&mut self) {
        self.index = self
            .events
            .iter()
            .enumerate()
            .filter(|(_, e)| !e.id.is_empty())
            .map(|(i, e)| (e.id.clone(), i))
            .collect();
    }

    fn purge_source(&mut self, key: &str) {
        self.events.retain(|e| e.source != key);
        self.rebuild_index();
    }

    pub fn prune_before(&mut self, cutoff_ms: i64) -> bool {
        let before = self.events.len();
        self.events.retain(|e| e.ts_ms >= cutoff_ms);
        let removed = self.events.len() != before;
        if removed {
            self.rebuild_index();
            self.events_dirty = true;
        }
        removed
    }

    fn repair_unknown_models(&mut self) -> bool {
        let mut pending: HashMap<String, HashMap<i64, Vec<usize>>> = HashMap::new();
        for (index, event) in self.events.iter().enumerate() {
            if model_from_log(&event.model) == "unknown" && !event.source.is_empty()
                && event.in_tok + event.cc + event.cr + event.out_tok > 0.0
            {
                pending.entry(event.source.clone()).or_default()
                    .entry(event.ts_ms).or_default().push(index);
            }
        }
        let mut dirty = false;
        for (source, by_time) in pending {
            let path = Path::new(&source);
            let Ok(meta) = fs::metadata(path) else { continue };
            let stamp = file_stamp(&meta);
            if self.manifest.model_repairs.get(&source) == Some(&stamp) { continue; }
            let Ok(mut file) = fs::File::open(path) else { continue };
            let Ok(mut state) = file_state_from_prefix(&mut file, path, 0) else { continue };
            let mut complete = true;
            for line in BufReader::new(file).split(b'\n') {
                let Ok(line) = line else { complete = false; break };
                let Ok(text) = std::str::from_utf8(&line) else { continue };
                let Some(recovered) = parse_line(text, &mut state) else { continue };
                if let Some(indices) = by_time.get(&recovered.ts_ms) {
                    for &index in indices {
                        dirty |= restore_unknown_model(&mut self.events[index], &recovered);
                    }
                }
            }
            if complete {
                self.manifest.model_repairs.insert(source, stamp);
                dirty = true;
            }
        }
        dirty
    }

    fn repair_billing_metadata(&mut self) -> bool {
        let mut pending: HashMap<String, HashMap<i64, Vec<usize>>> = HashMap::new();
        for (index, event) in self.events.iter().enumerate() {
            if !event.source.is_empty() && !event.id.starts_with("ag:")
                && (!self.manifest.billing_backfilled.contains(&event.source)
                    || !self.manifest.turn_backfilled.contains(&event.source))
                && event.in_tok + event.cc + event.cr + event.out_tok > 0.0
            {
                pending.entry(event.source.clone()).or_default()
                    .entry(event.ts_ms).or_default().push(index);
            }
        }
        let mut dirty = false;
        for (source, by_time) in pending {
            let path = Path::new(&source);
            let Ok(file) = fs::File::open(path) else { continue };
            let Ok(mut state) = file_state_from_prefix(&mut std::io::empty(), path, 0) else { continue };
            let mut complete = true;
            for line in BufReader::new(file).split(b'\n') {
                let Ok(line) = line else { complete = false; break };
                let Ok(text) = std::str::from_utf8(&line) else { continue };
                let Some(recovered) = parse_line(text, &mut state) else { continue };
                if let Some(indices) = by_time.get(&recovered.ts_ms) {
                    for &index in indices {
                        let cached = &mut self.events[index];
                        if cached.in_tok == recovered.in_tok && cached.cc == recovered.cc
                            && cached.cr == recovered.cr && cached.out_tok == recovered.out_tok
                            && cached.id.rsplit(':').next() == recovered.id.rsplit(':').next()
                        {
                            if recovered.service_tier.is_some() && (cached.service_tier != recovered.service_tier
                                || cached.service_tier_source.is_some()) {
                                cached.service_tier = recovered.service_tier.clone();
                                cached.service_tier_source = None;
                                dirty = true;
                            }
                            if cached.turn_id.is_empty() && !recovered.turn_id.is_empty() {
                                cached.turn_id = recovered.turn_id.clone();
                                dirty = true;
                            }
                        }
                    }
                }
            }
            if complete {
                self.manifest.turn_backfilled.insert(source.clone());
                self.manifest.billing_backfilled.insert(source);
                dirty = true;
            }
        }
        dirty
    }

    fn apply_runtime_billing(&mut self) -> bool {
        use crate::billing::TierSource;
        let mut dirty = false;
        for event in &mut self.events {
            if !event.id.starts_with("tok:") { continue; }
            // Explicit source-log metadata (including a standard fallback)
            // always wins over the requested tier in runtime diagnostics.
            if event.service_tier.is_some() && event.service_tier_source != Some(TierSource::CodexTurn) { continue; }
            let tier = self.manifest.runtime_billing.tier(&event.session, &event.turn_id);
            if tier != event.service_tier.as_deref() {
                event.service_tier = tier.map(String::from);
                event.service_tier_source = tier.map(|_| TierSource::CodexTurn);
                dirty = true;
            }
        }
        dirty
    }

    pub fn ingest(&mut self) -> bool {
        let mut dirty = self.repair_unknown_models();
        dirty |= self.repair_billing_metadata();
        for root in rollout_roots() {
            if !root.exists() {
                continue;
            }
            for entry in WalkDir::new(&root)
                .into_iter()
                .filter_map(|e| e.ok())
                .filter(|e| e.path().extension().map(|x| x == "jsonl").unwrap_or(false))
            {
                let path = entry.path();
                let key = path.to_string_lossy().to_string();
                let Ok(meta) = fs::metadata(path) else {
                    continue;
                };
                let size = meta.len();
                let mtime_ms = meta
                    .modified()
                    .ok()
                    .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);

                let mut offset = match self.manifest.files.get(&key).copied() {
                    Some((psize, pmtime, poff)) => {
                        if psize == size && pmtime == mtime_ms {
                            continue;
                        }
                        if size < poff {
                            self.purge_source(&key);
                            0
                        } else {
                            poff
                        }
                    }
                    None => 0,
                };

                let Ok(mut f) = fs::File::open(path) else {
                    continue;
                };
                // Replay through the same open handle. If the prefix cannot
                // be read in full, retry later without advancing the offset.
                let Ok(mut state) = file_state_from_prefix(&mut f, path, offset) else {
                    continue;
                };
                if f.seek(SeekFrom::Start(offset)).is_err() {
                    continue;
                }
                let mut buf = Vec::new();
                if f.read_to_end(&mut buf).is_err() {
                    continue;
                }
                let process_until = match buf.iter().rposition(|&b| b == b'\n') {
                    Some(i) => i + 1,
                    None => 0,
                };
                for line in buf[..process_until].split(|&b| b == b'\n') {
                    if line.is_empty() {
                        continue;
                    }
                    let Ok(s) = std::str::from_utf8(line) else {
                        continue;
                    };
                    if let Some(mut ev) = parse_line(s, &mut state) {
                        ev.source = key.clone();
                        if !ev.id.is_empty() {
                            if self.index.contains_key(&ev.id) {
                                continue;
                            }
                            self.index.insert(ev.id.clone(), self.events.len());
                        }
                        self.events.push(ev);
                    }
                }
                offset += process_until as u64;
                self.manifest.billing_backfilled.insert(key.clone());
                self.manifest.turn_backfilled.insert(key.clone());
                self.manifest.files.insert(key, (size, mtime_ms, offset));
                dirty = true;
            }
        }
        dirty |= self.ingest_antigravity();
        let runtime_dirty = codex_home().map(|home| self.manifest.runtime_billing.refresh(&home)).unwrap_or(false);
        dirty |= self.apply_runtime_billing();
        self.events_dirty |= dirty;
        dirty | runtime_dirty
    }

    fn ingest_antigravity(&mut self) -> bool {
        let mut dirty = false;
        for root in antigravity_roots() {
            if !root.exists() { continue; }
            for entry in WalkDir::new(&root).into_iter().filter_map(|entry| entry.ok()) {
                let path = entry.path();
                let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("");
                if name != "transcript_full.jsonl" && name != "transcript.jsonl" { continue; }
                // Both files contain the same requests; prefer the complete
                // transcript and never add the compact copy a second time.
                if name == "transcript.jsonl" && path.with_file_name("transcript_full.jsonl").exists() { continue; }
                let key = path.to_string_lossy().to_string();
                let Ok(meta) = fs::metadata(path) else { continue };
                let (size, stamp) = file_stamp(&meta);
                if self.manifest.files.get(&key).map(|(len, time, _)| (*len, *time)) == Some((size, stamp))
                    && self.manifest.billing_backfilled.contains(&key) { continue; }
                let Some(session) = path.strip_prefix(&root).ok().and_then(|p| p.components().next())
                    .and_then(|part| part.as_os_str().to_str()) else { continue };
                let Ok(text) = fs::read_to_string(path) else { continue };
                // Antigravity can rewrite a step after completion. Upsert by
                // session + step to update its counters without double-counting.
                for line in text.lines() {
                    let Some(event) = parse_antigravity_event(line, session, &key) else { continue };
                    if let Some(&index) = self.index.get(&event.id) {
                        let previous = &self.events[index];
                        if previous.model != event.model || previous.in_tok != event.in_tok
                            || previous.cc != event.cc || previous.cr != event.cr || previous.out_tok != event.out_tok
                            || previous.ts_ms != event.ts_ms || previous.tools != event.tools || previous.effort != event.effort
                            || previous.service_tier != event.service_tier
                        { self.events[index] = event; }
                    } else {
                        self.index.insert(event.id.clone(), self.events.len());
                        self.events.push(event);
                    }
                }
                self.manifest.billing_backfilled.insert(key.clone());
                self.manifest.files.insert(key, (size, stamp, size));
                dirty = true;
            }
        }
        dirty
    }
}

fn parse_ts_ms(v: &serde_json::Value) -> Option<i64> {
    let ts = v.get("timestamp")?.as_str()?;
    Some(DateTime::parse_from_rfc3339(ts).ok()?.timestamp_millis())
}

fn num(v: Option<&serde_json::Value>) -> f64 {
    v.and_then(|x| x.as_f64()).unwrap_or(0.0)
}

fn parse_rate_window(v: Option<&serde_json::Value>) -> Option<RateLimitWindowEvent> {
    let v = v?;
    Some(RateLimitWindowEvent {
        used_percent: num(v.get("used_percent")),
        window_minutes: v
            .get("window_minutes")
            .and_then(|x| x.as_u64())
            .unwrap_or(0),
        resets_at: v.get("resets_at").and_then(|x| x.as_i64()).unwrap_or(0),
    })
}

fn parse_rate_limit(v: &serde_json::Value) -> Option<RateLimitEvent> {
    let r = v.get("rate_limits")?;
    Some(RateLimitEvent {
        limit_id: r
            .get("limit_id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        plan_type: r
            .get("plan_type")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        primary: parse_rate_window(r.get("primary")),
        secondary: parse_rate_window(r.get("secondary")),
    })
}

fn update_state_from_value(v: &serde_json::Value, state: &mut FileState) {
    match v.get("type").and_then(|x| x.as_str()) {
        Some("session_meta") => {
            state.turn_id.clear();
            state.session_tier = v.get("payload").and_then(crate::billing::from_value);
            state.service_tier = state.session_tier.clone();
            state.response_tier = None;
            if let Some(id) = v
                .get("payload")
                .and_then(|p| p.get("session_id").or_else(|| p.get("id")))
                .and_then(|x| x.as_str())
            {
                state.session = id.to_string();
            }
        }
        Some("turn_context") => {
            let Some(payload) = v.get("payload") else {
                return;
            };
            state.turn_id = payload.get("turn_id").and_then(|v| v.as_str()).unwrap_or("").into();
            state.service_tier = crate::billing::from_value(payload).or_else(|| state.session_tier.clone());
            state.response_tier = None;
            let explicit_model = payload.get("model").and_then(|x| x.as_str());
            let settings_model = payload.get("collaboration_mode")
                .and_then(|c| c.get("settings"))
                .and_then(|s| s.get("model")).and_then(|x| x.as_str());
            if let Some(model) = explicit_model.filter(|m| model_from_log(m) != "unknown")
                .or_else(|| settings_model.filter(|m| model_from_log(m) != "unknown"))
                .or(explicit_model)
            {
                state.model = model_from_log(model);
            }
            if let Some(effort) = payload
                .get("effort")
                .or_else(|| {
                    payload
                        .get("collaboration_mode")
                        .and_then(|c| c.get("settings"))
                        .and_then(|s| s.get("reasoning_effort"))
                })
                .and_then(|x| x.as_str())
            {
                state.effort = effort.to_string();
            }
        }
        Some("event_msg") => {
            let Some(payload) = v.get("payload") else { return };
            let turn = payload.get("turn_id").and_then(|v| v.as_str()).unwrap_or("");
            match payload.get("type").and_then(|v| v.as_str()) {
                Some("task_started") => {
                    state.turn_id = turn.into();
                    state.service_tier = state.session_tier.clone();
                    state.response_tier = None;
                }
                Some("task_complete" | "turn_aborted") if turn.is_empty() || turn == state.turn_id => {
                    state.turn_id.clear();
                    state.service_tier = state.session_tier.clone();
                    state.response_tier = None;
                }
                _ => {}
            }
        }
        _ => {}
    }
}

fn parse_line(line: &str, state: &mut FileState) -> Option<RawEvent> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    match v.get("type")?.as_str()? {
        "session_meta" => {
            update_state_from_value(&v, state);
            None
        }
        "turn_context" => {
            update_state_from_value(&v, state);
            None
        }
        "event_msg" => {
            update_state_from_value(&v, state);
            let event = parse_event_msg(&v, state);
            if v.pointer("/payload/type").and_then(|v| v.as_str()) == Some("token_count")
                && v.pointer("/payload/info").is_some_and(|v| !v.is_null()) {
                state.response_tier = None;
            }
            event
        }
        "response_item" => {
            if let Some(payload) = v.get("payload") {
                let typ = payload.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if payload.get("role").and_then(|v| v.as_str()) != Some("user") && !typ.ends_with("_call") {
                    if let Some(tier) = crate::billing::from_value(payload) { state.response_tier = Some(tier); }
                }
            }
            parse_response_item(&v, state)
        }
        _ => None,
    }
}

fn parse_event_msg(v: &serde_json::Value, state: &FileState) -> Option<RawEvent> {
    let payload = v.get("payload")?;
    if payload.get("type").and_then(|x| x.as_str()) != Some("token_count") {
        return None;
    }
    let ts_ms = parse_ts_ms(v)?;
    let Some(info) = payload.get("info").filter(|x| !x.is_null()) else {
        return parse_rate_limit(payload).map(|rate_limit| RawEvent {
            ts_ms,
            session: state.session.clone(),
            model: String::new(),
            in_tok: 0.0,
            cc: 0.0,
            cr: 0.0,
            out_tok: 0.0,
            tools: Vec::new(),
            id: format!("rate:{}:{ts_ms}", state.session),
            source: String::new(),
            effort: state.effort.clone(),
            service_tier: None,
            turn_id: String::new(), service_tier_source: None,
            rate_limit: Some(rate_limit),
        });
    };
    let usage = info.get("last_token_usage")?;
    let input_total = num(usage.get("input_tokens"));
    let cached = num(usage.get("cached_input_tokens"));
    let output = num(usage.get("output_tokens"));
    let uncached = (input_total - cached).max(0.0);
    let total = info
        .get("total_token_usage")
        .and_then(|u| u.get("total_tokens"))
        .and_then(|x| x.as_u64())
        .unwrap_or(ts_ms as u64);
    let session = state.session.clone();
    Some(RawEvent {
        ts_ms,
        session: session.clone(),
        model: state.model.clone(),
        in_tok: uncached,
        cc: 0.0,
        cr: cached,
        out_tok: output,
        tools: Vec::new(),
        id: format!("tok:{session}:{total}"),
        source: String::new(),
        effort: state.effort.clone(),
        service_tier: crate::billing::from_value(payload)
            .or_else(|| state.response_tier.clone()).or_else(|| state.service_tier.clone()),
        turn_id: payload.get("turn_id").and_then(|v| v.as_str()).unwrap_or(&state.turn_id).into(),
        service_tier_source: None,
        rate_limit: parse_rate_limit(payload),
    })
}

fn parse_response_item(v: &serde_json::Value, state: &FileState) -> Option<RawEvent> {
    let payload = v.get("payload")?;
    let typ = payload.get("type").and_then(|x| x.as_str()).unwrap_or("");
    let tool = match typ {
        "function_call" => payload
            .get("name")
            .and_then(|x| x.as_str())
            .unwrap_or("function_call"),
        "web_search_call" => "web_search",
        "tool_search_call" => "tool_search",
        other if other.ends_with("_call") => other.trim_end_matches("_call"),
        _ => return None,
    };
    let ts_ms = parse_ts_ms(v)?;
    let id = payload
        .get("id")
        .or_else(|| payload.get("call_id"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("tool:{}:{}:{}", state.session, tool, ts_ms));
    Some(RawEvent {
        ts_ms,
        session: state.session.clone(),
        model: String::new(),
        in_tok: 0.0,
        cc: 0.0,
        cr: 0.0,
        out_tok: 0.0,
        tools: vec![tool.to_string()],
        id: format!("tool:{id}"),
        source: String::new(),
        effort: state.effort.clone(),
        service_tier: None,
        turn_id: String::new(), service_tier_source: None,
        rate_limit: None,
    })
}
