// Query the official CLI, not credentials or private service endpoints.
// https://antigravity.google/docs/cli/commands/usage/
use crate::model::RateLimitHistoryPoint;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::PathBuf;
use std::sync::{mpsc, Mutex};
use std::time::Duration;

static REFRESH_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Quota {
    pub id: String,
    pub label: String,
    pub family: String,
    pub remaining_percent: f64,
    pub window_minutes: u64,
    pub resets_at: i64,
    pub history: Vec<RateLimitHistoryPoint>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Cache { fetched_at_ms: i64, quotas: Vec<Quota> }

fn cache_path() -> Option<PathBuf> {
    Some(dirs::cache_dir()?.join("codexscope/antigravity_quotas.json"))
}

fn load() -> Cache {
    cache_path().and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
}

pub fn load_quotas() -> Vec<Quota> { load().quotas }

fn cli_path() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    #[cfg(target_os = "windows")]
    let candidates = [home.join(".gemini/bin/agy.exe")];
    #[cfg(not(target_os = "windows"))]
    let candidates = [home.join(".gemini/bin/agy"), home.join(".local/bin/agy"),
        PathBuf::from("/usr/local/bin/agy"), PathBuf::from("/opt/homebrew/bin/agy")];
    candidates.into_iter().find(|path| path.is_file())
}

fn query() -> Result<Vec<Quota>, ()> {
    // The CLI's updater can launch a detached console outside our ConPTY.
    // Quota reads must not trigger CLI maintenance. This override is inherited
    // only by this query and does not change normal Antigravity launches.
    let mut child = crate::background_process::spawn_with_env(cli_path().ok_or(())?.as_os_str(),
        &["usage", "--json"], &[("AGY_CLI_DISABLE_AUTO_UPDATE", "true")])
        .map_err(|_| ())?;
    drop(child.stdin.take());
    let mut stdout = child.stdout.take().ok_or(())?;
    let (send, recv) = mpsc::channel();
    std::thread::spawn(move || {
        let mut text = String::new();
        let result = stdout.read_to_string(&mut text).map(|_| text);
        let _ = send.send(result);
    });
    let result = recv.recv_timeout(Duration::from_secs(25));
    if result.is_err() { let _ = child.kill(); }
    let status = child.wait().map_err(|_| ())?;
    if !status.success() { return Err(()); }
    let text = result.map_err(|_| ())?.map_err(|_| ())?;
    parse(&text)
}

fn parse(text: &str) -> Result<Vec<Quota>, ()> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(|_| ())?;
    if value.get("status").and_then(|v| v.as_str()).is_some_and(|v| !v.eq_ignore_ascii_case("success")) {
        return Err(());
    }
    // The documented JSON envelope returns quota rows in response as TSV.
    // Never interpret a token-count limit as a percentage.
    let response = value.get("response").and_then(|v| v.as_str()).ok_or(())?;
    let mut quotas = Vec::new();
    for row in response.lines() {
        let cells: Vec<_> = row.split('\t').map(str::trim).collect();
        if cells.len() < 3 { continue; }
        let group = cells[0].to_lowercase();
        let (family, name) = if group.contains("gemini") { ("gemini", "Gemini") }
            else if group.contains("claude") || group.contains("gpt") { ("claude", "Claude/GPT") }
            else { continue };
        let window = cells[1].to_lowercase();
        let (suffix, minutes, label) = if window.contains("weekly") { ("week", 10080, "周") }
            else if window.contains("five hour") { ("5h", 300, "5小时") }
            else { continue };
        let Some(percent) = cells[2].strip_suffix('%').and_then(|s| s.parse::<f64>().ok()) else { continue };
        if !percent.is_finite() || !(0.0..=100.0).contains(&percent) { continue; }
        let resets_at = cells.get(3).and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|date| date.timestamp()).unwrap_or(0);
        quotas.push(Quota { id: format!("{family}-{suffix}"), label: format!("{name}·{label}"),
            family: family.into(), remaining_percent: percent, window_minutes: minutes,
            resets_at, history: Vec::new() });
    }
    if quotas.is_empty() { Err(()) } else { Ok(quotas) }
}

pub fn refresh_cache(force: bool) -> bool {
    let Ok(_guard) = REFRESH_LOCK.try_lock() else { return false };
    let now = chrono::Utc::now().timestamp_millis();
    let previous = load();
    if !force && now - previous.fetched_at_ms < 2 * 60 * 1000 { return false; }
    let Ok(mut quotas) = query() else { return false };
    let now = chrono::Utc::now().timestamp_millis();
    for quota in &mut quotas {
        if let Some(old) = previous.quotas.iter().find(|old| old.id == quota.id) {
            quota.history = old.history.clone();
        }
        quota.history.push(RateLimitHistoryPoint { timestamp_ms: now,
            remaining_percent: quota.remaining_percent, secondary_remaining_percent: None,
            local_cumulative_tokens: None, local_cumulative_cost: None });
        quota.history.retain(|point| point.timestamp_ms >= now - 400 * 24 * 60 * 60 * 1000);
        crate::account_usage::compact_rate_limit_history(&mut quota.history, now);
    }
    let Some(path) = cache_path() else { return false };
    if let Some(parent) = path.parent() { let _ = std::fs::create_dir_all(parent); }
    let cache = Cache { fetched_at_ms: now, quotas };
    serde_json::to_string(&cache).ok().is_some_and(|text| std::fs::write(path, text).is_ok())
}
