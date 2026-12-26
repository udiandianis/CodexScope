// Token pricing. OpenAI-published prices are the first source for OpenAI/Codex
// model ids. Fallbacks then fill gaps from models.dev, LiteLLM, and a bundled
// LiteLLM snapshot.
//
// Matching is layered: exact id → normalized id (strip provider path prefix +
// unify the ".'↔'p" version separator, e.g. "glm-5.1" ⇄ "glm-5p1").
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, SystemTime};

// Process-wide memoized price table. Loaded once off the main thread (see
// reload_shared) and refreshed every 24h, so build_dashboard — which holds
// BUILD_LOCK — only ever does a cheap Arc clone, never JSON parsing or network.
static PRICING: OnceLock<RwLock<Arc<Pricing>>> = OnceLock::new();

const MODELSDEV_URL: &str = "https://models.dev/api.json";
const LITELLM_URL: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60); // 24h
                                                             // Bundled LiteLLM price table snapshot — offline fallback so a first launch
                                                             // with no network (and no prior cache) still prices the common third-party
                                                             // models, not just the few hardcoded in `ingest_builtin`. Live sources, when
                                                             // reachable, are ingested first and win.
const LITELLM_SNAPSHOT: &str = include_str!("../snapshots/litellm.json");

#[derive(Clone, Default)]
pub struct ModelPrice {
    pub input: f64,        // per-token USD
    pub output: f64,       // per-token USD
    pub cache_create: f64, // per-token USD
    pub cache_read: f64,   // per-token USD
    // Some models charge a higher rate when the complete input context for a
    // request crosses a threshold. Zero means the model has no tiered rate.
    pub long_context_threshold: f64,
    pub long_input: f64,
    pub long_output: f64,
    pub long_cache_create: f64,
    pub long_cache_read: f64,
}

impl ModelPrice {
    fn cost(&self, input: f64, output: f64, cache_create: f64, cache_read: f64) -> f64 {
        let long = self.long_context_threshold > 0.0
            && input + cache_create + cache_read > self.long_context_threshold;
        let (i, o, w, r) = if long {
            (self.long_input, self.long_output, self.long_cache_create, self.long_cache_read)
        } else { (self.input, self.output, self.cache_create, self.cache_read) };
        input * i + output * o + cache_create * w + cache_read * r
    }
    fn is_zero(&self) -> bool {
        self.input == 0.0
            && self.output == 0.0
            && self.cache_create == 0.0
            && self.cache_read == 0.0
    }
}

pub struct Pricing {
    exact: HashMap<String, ModelPrice>,
    norm: HashMap<String, ModelPrice>,
    fast: HashMap<String, ModelPrice>,
}

/// Strip provider path prefix (after last '/') and unify version separators
/// so "z-ai/glm-5.1", "glm-5p1" and "glm-5.1" all collapse to one key.
fn normalize_key(s: &str) -> String {
    canonical_model_id(s).replace('.', "p")
}

/// Antigravity effort/Thinking labels select inference settings, not a new
/// billing model. Keep other providers' names intact.
pub(crate) fn canonical_model_id(s: &str) -> String {
    let mut model = bare(s).trim().to_lowercase();
    // Antigravity can use an API id or the picker label in exported logs.
    // Normalize Claude labels before the shared inference-setting suffixes.
    if model.starts_with("claude-") || model.starts_with("claude_") || model.starts_with("claude ") {
        model = model.replace(" (thinking)", "-thinking")
            .split_whitespace().collect::<Vec<_>>().join("-")
            .replace('_', "-").replace('.', "-");
    }
    if model.starts_with("gemini-") || model.starts_with("claude-") {
        model = model.replace('_', "-");
        if model.starts_with("claude-") { model = model.replace('.', "-"); }
        loop {
            let suffix = [" (thinking)", "-thinking", "-low", "-medium", "-high", "-xhigh"]
                .into_iter().find(|suffix| model.ends_with(suffix));
            let Some(suffix) = suffix else { break };
            model.truncate(model.len() - suffix.len());
        }
    }
    model
}

fn bare(s: &str) -> &str {
    s.rsplit('/').next().unwrap_or(s)
}

fn undated_model_id(model: &str) -> String {
    let key = canonical_model_id(model);
    if key.is_ascii() && key.len() >= 11 && key.as_bytes()[key.len() - 11] == b'-'
        && key[key.len() - 10..].bytes().enumerate().all(|(i, c)|
            if i == 4 || i == 7 { c == b'-' } else { c.is_ascii_digit() }) {
        key[..key.len() - 11].into()
    } else if key.is_ascii() && key.len() >= 9 && key.as_bytes()[key.len() - 9] == b'-'
        && key[key.len() - 8..].bytes().all(|c| c.is_ascii_digit()) {
        key[..key.len() - 9].into()
    } else { key }
}

fn cache_dir() -> Option<PathBuf> {
    let dir = dirs::cache_dir()?.join("codexscope");
    let _ = fs::create_dir_all(&dir);
    Some(dir)
}

/// A models.dev payload: at least one provider with a non-empty `models` map.
fn valid_modelsdev(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| {
            v.as_object().map(|root| {
                root.values().any(|p| {
                    p.get("models")
                        .and_then(|m| m.as_object())
                        .map(|m| !m.is_empty())
                        .unwrap_or(false)
                })
            })
        })
        .unwrap_or(false)
}

/// A LiteLLM payload: at least one entry carrying a per-token cost field.
fn valid_litellm(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| {
            v.as_object().map(|root| {
                root.values().filter_map(|m| m.as_object()).any(|m| {
                    m.contains_key("input_cost_per_token")
                        || m.contains_key("output_cost_per_token")
                })
            })
        })
        .unwrap_or(false)
}

/// Read a fresh (<24h) cache for `name`, else fetch `url` & cache it, else fall
/// back to any stale cache. Returns the raw JSON text. `valid` gates what gets
/// written to the cache: a 200 carrying a JSON error envelope (CDN/proxy/rate
/// limit) would otherwise poison the cache for 24h with zero usable prices, so
/// we only persist a body that actually parses as a price table — and keep the
/// previous good cache otherwise.
fn fetch_cached(name: &str, url: &str, valid: impl Fn(&str) -> bool) -> Option<String> {
    let path = cache_dir()?.join(format!("{name}.json"));
    if let Ok(meta) = fs::metadata(&path) {
        let fresh = meta
            .modified()
            .ok()
            .and_then(|m| SystemTime::now().duration_since(m).ok())
            .map(|age| age < MAX_AGE)
            .unwrap_or(false);
        if fresh {
            if let Ok(t) = fs::read_to_string(&path) {
                return Some(t);
            }
        }
    }
    // fetch fresh — only overwrite the cache if the body validates as a table
    if let Ok(resp) = ureq::get(url).timeout(Duration::from_secs(10)).call() {
        if let Ok(text) = resp.into_string() {
            if valid(&text) {
                let _ = fs::write(&path, &text);
                return Some(text);
            }
        }
    }
    // stale cache as last resort
    fs::read_to_string(&path).ok()
}

impl Pricing {
    pub fn load() -> Self {
        let mut p = Pricing {
            exact: HashMap::new(),
            norm: HashMap::new(),
            fast: HashMap::new(),
        };
        // 1. OpenAI official pricing snapshot - inserted first, so it wins on
        //    conflict for OpenAI/Codex model ids.
        p.ingest_openai_official();
        p.ingest_google_official();
        p.ingest_anthropic_official();
        p.ingest_fast_official();
        // 2. models.dev - fills gaps the official snapshot doesn't cover.
        if let Some(text) = fetch_cached("modelsdev", MODELSDEV_URL, valid_modelsdev) {
            p.ingest_modelsdev(&text);
        }
        // 3. LiteLLM - fills gaps models.dev doesn't cover.
        if let Some(text) = fetch_cached("litellm", LITELLM_URL, valid_litellm) {
            p.ingest_litellm(&text);
        }
        // 4. bundled LiteLLM snapshot - offline fallback for anything the live
        //    sources didn't supply (only fills gaps; live prices already won).
        p.ingest_litellm(LITELLM_SNAPSHOT);
        // 5. legacy non-OpenAI backstop (last resort).
        p.ingest_legacy_fallbacks();
        p
    }

    /// Just the built-in snapshot — no disk, no network. Returned by `shared()`
    /// before the background loader has run, so common bundled models still
    /// price during the first moments after launch.
    fn builtin_only() -> Self {
        let mut p = Pricing {
            exact: HashMap::new(),
            norm: HashMap::new(),
            fast: HashMap::new(),
        };
        p.ingest_openai_official();
        p.ingest_google_official();
        p.ingest_anthropic_official();
        p.ingest_fast_official();
        p.ingest_legacy_fallbacks();
        p
    }

    /// The process-wide memoized price table (cheap Arc clone). Never blocks on
    /// disk/network — until `reload_shared` has populated the cell it returns the
    /// built-in snapshot, so callers holding BUILD_LOCK are never stalled.
    pub fn shared() -> Arc<Pricing> {
        if let Some(lock) = PRICING.get() {
            if let Ok(g) = lock.read() {
                return g.clone();
            }
        }
        Arc::new(Pricing::builtin_only())
    }

    /// Load the full table (cache read + network on cold/stale cache) and swap it
    /// into the shared cell. MUST run on a background thread — never the main
    /// thread or a BUILD_LOCK holder — since the fetch can block up to ~20s.
    pub fn reload_shared() {
        let p = Arc::new(Pricing::load());
        match PRICING.get() {
            Some(lock) => {
                if let Ok(mut g) = lock.write() {
                    *g = p;
                }
            }
            None => {
                let _ = PRICING.set(RwLock::new(p));
            }
        }
    }

    fn insert(&mut self, id: &str, price: ModelPrice) {
        if price.is_zero() {
            return;
        }
        self.exact
            .entry(id.to_string())
            .or_insert_with(|| price.clone());
        self.exact
            .entry(bare(id).to_string())
            .or_insert_with(|| price.clone());
        self.norm.entry(normalize_key(id)).or_insert(price);
    }

    // models.dev: { provider: { models: { id: { cost: {input,output,cache_read,cache_write} } } } }
    // cost is per-1M tokens → divide by 1e6 for per-token.
    fn ingest_modelsdev(&mut self, text: &str) {
        let Ok(json) = serde_json::from_str::<serde_json::Value>(text) else {
            return;
        };
        let Some(root) = json.as_object() else { return };
        // gather (id, price); bare ids (no '/') first so official-vendor prices win
        let mut entries: Vec<(String, ModelPrice)> = Vec::new();
        for prov in root.values() {
            let Some(models) = prov.get("models").and_then(|m| m.as_object()) else {
                continue;
            };
            for (id, m) in models {
                let Some(c) = m.get("cost").and_then(|c| c.as_object()) else {
                    continue;
                };
                let g = |k: &str| c.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0);
                let price = ModelPrice {
                    input: g("input") / 1e6,
                    output: g("output") / 1e6,
                    cache_create: g("cache_write") / 1e6,
                    cache_read: g("cache_read") / 1e6,
                    ..Default::default()
                };
                entries.push((id.clone(), price));
            }
        }
        entries.sort_by_key(|(id, _)| id.contains('/')); // false(0)=bare first
        for (id, price) in entries {
            self.insert(&id, price);
        }
    }

    // LiteLLM: { key: { input_cost_per_token, output_cost_per_token, ... } } — already per-token.
    fn ingest_litellm(&mut self, text: &str) {
        let Ok(json) = serde_json::from_str::<serde_json::Value>(text) else {
            return;
        };
        let Some(root) = json.as_object() else { return };
        let mut entries: Vec<(String, ModelPrice)> = Vec::new();
        for (id, m) in root {
            let Some(o) = m.as_object() else { continue };
            let g = |k: &str| o.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0);
            // Explicit accelerated prices can fill models outside the official
            // snapshot. A standard price alone never implies a Fast multiplier.
            if g("input_cost_per_token_priority") > 0.0 && g("output_cost_per_token_priority") > 0.0 {
                let mut fast = ModelPrice {
                    input: g("input_cost_per_token_priority"),
                    output: g("output_cost_per_token_priority"),
                    cache_create: g("cache_creation_input_token_cost_priority"),
                    cache_read: g("cache_read_input_token_cost_priority"),
                    ..Default::default()
                };
                for (suffix, threshold) in [("272k_tokens_priority", 272_000.0), ("200k_tokens_priority", 200_000.0)] {
                    let i = g(&format!("input_cost_per_token_above_{suffix}"));
                    let out = g(&format!("output_cost_per_token_above_{suffix}"));
                    if i > 0.0 && out > 0.0 {
                        fast.long_context_threshold = threshold; fast.long_input = i; fast.long_output = out;
                        fast.long_cache_create = g(&format!("cache_creation_input_token_cost_above_{suffix}"));
                        fast.long_cache_read = g(&format!("cache_read_input_token_cost_above_{suffix}"));
                        break;
                    }
                }
                self.fast.entry(undated_model_id(id)).or_insert(fast);
            }
            let price = ModelPrice {
                input: g("input_cost_per_token"),
                output: g("output_cost_per_token"),
                cache_create: g("cache_creation_input_token_cost"),
                cache_read: g("cache_read_input_token_cost"),
                ..Default::default()
            };
            entries.push((id.clone(), price));
        }
        entries.sort_by_key(|(id, _)| id.contains('/'));
        for (id, price) in entries {
            self.insert(&id, price);
        }
    }

    // OpenAI API pricing, standard processing / short context, USD per token.
    // Source: https://developers.openai.com/api/docs/pricing
    fn ingest_openai_official(&mut self) {
        let mk = |i: f64, o: f64, cc: f64, cr: f64| ModelPrice {
            input: i,
            output: o,
            cache_create: cc,
            cache_read: cr,
            ..Default::default()
        };
        let tiered = |i: f64, o: f64, cc: f64, cr: f64| ModelPrice {
            input: i,
            output: o,
            cache_create: cc,
            cache_read: cr,
            long_context_threshold: 272_000.0,
            long_input: i * 2.0,
            long_output: o * 1.5,
            long_cache_create: cc * 2.0,
            long_cache_read: cr * 2.0,
        };
        let b: &[(&str, ModelPrice)] = &[
            ("gpt-6.3-astra", tiered(8e-6, 40e-6, 10e-6, 0.4e-6)),
            ("gpt-6.2-astra", tiered(8e-6, 40e-6, 10e-6, 0.4e-6)),
            ("gpt-6.2-sol", tiered(2e-6, 10e-6, 2.5e-6, 0.1e-6)),
            ("gpt-6.1-terra", tiered(1e-6, 5e-6, 1.25e-6, 0.05e-6)),
            ("gpt-6-astra", tiered(10e-6, 50e-6, 12.5e-6, 1e-6)),
            ("gpt-6.1-sol", tiered(2e-6, 10e-6, 2.5e-6, 0.1e-6)),
            ("gpt-6-sol", tiered(2e-6, 10e-6, 2.5e-6, 0.2e-6)),
            ("gpt-6-luna", tiered(0.1e-6, 0.5e-6, 0.125e-6, 0.01e-6)),
            ("gpt-5.6", mk(5e-6, 30e-6, 0.0, 0.5e-6)),
            ("gpt-5.6-sol", tiered(5e-6, 30e-6, 6.25e-6, 0.5e-6)),
            ("gpt-5.6-terra", tiered(2e-6, 12e-6, 2.5e-6, 0.2e-6)),
            ("gpt-5.6-luna", tiered(0.2e-6, 1.2e-6, 0.25e-6, 0.02e-6)),
            ("gpt-5.5", mk(5e-6, 30e-6, 0.0, 0.5e-6)),
            ("gpt-5.5-2026-04-23", mk(5e-6, 30e-6, 0.0, 0.5e-6)),
            ("gpt-5.4", mk(2.5e-6, 15e-6, 0.0, 0.25e-6)),
            ("gpt-5.4-2026-03-05", mk(2.5e-6, 15e-6, 0.0, 0.25e-6)),
            ("gpt-5.4-mini", mk(0.75e-6, 4.5e-6, 0.0, 0.075e-6)),
            (
                "gpt-5.4-mini-2026-03-17",
                mk(0.75e-6, 4.5e-6, 0.0, 0.075e-6),
            ),
            ("gpt-5.4-nano", mk(0.20e-6, 1.25e-6, 0.0, 0.02e-6)),
            (
                "gpt-5.4-nano-2026-03-17",
                mk(0.20e-6, 1.25e-6, 0.0, 0.02e-6),
            ),
            ("chat-latest", mk(5e-6, 30e-6, 0.0, 0.5e-6)),
            ("gpt-5.3-codex", mk(1.75e-6, 14e-6, 0.0, 0.175e-6)),
        ];
        for (id, price) in b {
            self.insert(id, price.clone());
        }
    }

    fn ingest_google_official(&mut self) {
        // https://aistudio.google.com/docs/pricing
        // https://antigravity.google/blog/gemini-3-7-flash-in-google-antigravity/
        // Standard pricing, checked 2026-12-13. Thinking is included in output.
        for (model, input, output, cached) in [
            ("gemini-4-hydrogen", 1.5, 7.5, 0.075),
            ("gemini-4-neon", 3.0, 15.0, 0.15),
            ("gemini-4-carbon", 4.0, 20.0, 0.20),
            ("gemini-4-argon", 4.0, 20.0, 0.20),
            ("gemini-3.8-flash", 0.75, 3.75, 0.075),
            ("gemini-3.7-flash", 0.75, 3.75, 0.075),
            ("gemini-3.6-flash", 0.75, 3.75, 0.075),
        ] {
            self.insert(model, ModelPrice {
                input: input / 1e6, output: output / 1e6,
                cache_create: input / 1e6, cache_read: cached / 1e6,
                ..Default::default()
            });
        }
        for model in ["gemini-3.1-pro", "gemini-3.1-pro-preview", "gemini-3.1-pro-preview-customtools"] {
            self.insert(model, ModelPrice {
                input: 2e-6, output: 12e-6, cache_create: 2e-6, cache_read: 0.2e-6,
                long_context_threshold: 200_000.0,
                long_input: 4e-6, long_output: 18e-6,
                long_cache_create: 4e-6, long_cache_read: 0.4e-6,
            });
        }
    }

    fn ingest_anthropic_official(&mut self) {
        // https://platform.claude.com/docs/en/about-claude/pricing
        // Standard global API rates, checked 2026-12-26. Cache writes use 5m TTL.
        // Thinking tokens are already part of the output count in usage logs.
        for (model, input, output, write, cached) in [
            ("claude-sonnet-5-6", 2.0, 10.0, 2.5, 0.1),
            ("claude-sonnet-5-5", 2.0, 10.0, 2.5, 0.1),
            ("claude-sonnet-5", 2.0, 10.0, 2.5, 0.2),
            ("claude-opus-5-6", 4.0, 20.0, 5.0, 0.2),
            ("claude-opus-5-5", 4.0, 20.0, 5.0, 0.2),
            ("claude-opus-5", 5.0, 25.0, 6.25, 0.5),
            ("claude-fable-5-2", 8.0, 40.0, 10.0, 0.2),
            ("claude-fable-5-1", 10.0, 50.0, 12.5, 0.25),
            ("claude-fable-5", 10.0, 50.0, 12.5, 1.0),
            ("claude-mythos-5-2", 8.0, 40.0, 10.0, 0.2),
            ("claude-mythos-5-1", 10.0, 50.0, 12.5, 0.25),
            ("claude-mythos-5", 10.0, 50.0, 12.5, 1.0),
            ("claude-opus-4-8", 5.0, 25.0, 6.25, 0.5),
            ("claude-opus-4-7", 5.0, 25.0, 6.25, 0.5),
            ("claude-opus-4-6", 5.0, 25.0, 6.25, 0.5),
            ("claude-opus-4-5", 5.0, 25.0, 6.25, 0.5),
            ("claude-opus-4-1", 15.0, 75.0, 18.75, 1.5),
            ("claude-opus-4", 15.0, 75.0, 18.75, 1.5),
            ("claude-sonnet-4-6", 3.0, 15.0, 3.75, 0.3),
            ("claude-sonnet-4-5", 3.0, 15.0, 3.75, 0.3),
            ("claude-sonnet-4", 3.0, 15.0, 3.75, 0.3),
            ("claude-haiku-4-5", 1.0, 5.0, 1.25, 0.1),
        ] {
            self.insert(model, ModelPrice {
                input: input / 1e6, output: output / 1e6,
                cache_create: write / 1e6, cache_read: cached / 1e6,
                ..Default::default()
            });
        }
        // Haiku 5.5 tiers by the complete prompt, including cached input.
        // The higher tier applies to the whole request only above 100K.
        self.insert("claude-haiku-5-5", ModelPrice {
            input: 0.1e-6, output: 0.5e-6,
            cache_create: 0.125e-6, cache_read: 0.01e-6,
            long_context_threshold: 100_000.0,
            long_input: 0.5e-6, long_output: 2.5e-6,
            long_cache_create: 0.625e-6, long_cache_read: 0.05e-6,
        });
    }

    fn ingest_fast_official(&mut self) {
        // Explicit provider rates, checked 2026-12-26. Do not apply one global
        // multiplier: GPT-5.5, GPT-4o and Gemini have different Fast premiums.
        // https://developers.openai.com/api/docs/pricing
        // https://platform.claude.com/docs/en/about-claude/pricing#fast-mode-pricing
        // https://aistudio.google.com/docs/pricing
        let mk = |i: f64, o: f64, w: f64, r: f64| ModelPrice {
            input: i / 1e6, output: o / 1e6, cache_create: w / 1e6, cache_read: r / 1e6,
            ..Default::default()
        };
        for (id, i, o, w, r) in [
            ("gpt-6.3-astra", 16.0, 80.0, 20.0, 0.8),
            ("gpt-6.2-astra", 16.0, 80.0, 20.0, 0.8),
            ("gpt-6.2-sol", 4.0, 20.0, 5.0, 0.2),
            ("gpt-6.1-terra", 2.0, 10.0, 2.5, 0.1),
            ("gpt-6-luna", 0.2, 1.0, 0.25, 0.02),
            ("gpt-6-astra", 20.0, 100.0, 25.0, 2.0),
            ("gpt-6.1-sol", 4.0, 20.0, 5.0, 0.2),
            ("gpt-6-sol", 4.0, 20.0, 5.0, 0.4),
            ("gpt-5.6-sol", 10.0, 60.0, 12.5, 1.0),
            ("gpt-5.6", 10.0, 60.0, 12.5, 1.0),
            ("gpt-5.6-terra", 4.0, 24.0, 5.0, 0.4),
            ("gpt-5.6-luna", 0.4, 2.4, 0.5, 0.04),
        ] {
            let mut p = mk(i, o, w, r);
            p.long_context_threshold = 272_000.0;
            p.long_input = p.input * 2.0;
            p.long_output = p.output * 1.5;
            p.long_cache_create = p.cache_create * 2.0;
            p.long_cache_read = p.cache_read * 2.0;
            self.fast.insert(id.into(), p);
        }
        for (id, i, o, r) in [
            ("gpt-5.5", 12.5, 75.0, 1.25),
            ("gpt-5.4", 5.0, 30.0, 0.5),
            ("gpt-5.4-mini", 1.5, 9.0, 0.15),
            ("gpt-5.2", 3.5, 28.0, 0.35),
            ("gpt-5.1", 2.5, 20.0, 0.25),
            ("gpt-4.1", 3.5, 14.0, 0.875),
            ("gpt-4.1-mini", 0.7, 2.8, 0.175),
            ("gpt-4o", 4.25, 17.0, 2.125),
            ("gpt-4o-mini", 0.25, 1.0, 0.125),
        ] { self.fast.insert(id.into(), mk(i, o, 0.0, r)); }
        for (id, i, o, w, r) in [
            ("claude-fable-5-2", 16.0, 80.0, 20.0, 0.4),
            ("claude-mythos-5-2", 16.0, 80.0, 20.0, 0.4),
            ("claude-opus-5-6", 8.0, 40.0, 10.0, 0.4),
            ("claude-opus-5-5", 8.0, 40.0, 10.0, 0.4),
            ("claude-opus-5", 10.0, 50.0, 12.5, 1.0),
            ("gemini-4-carbon", 7.2, 36.0, 7.2, 0.36),
            ("gemini-4-neon", 5.4, 27.0, 5.4, 0.27),
            ("gemini-4-hydrogen", 2.7, 13.5, 2.7, 0.135),
            ("gemini-3.8-flash", 1.35, 6.75, 1.35, 0.135),
            ("gemini-3.7-flash", 1.35, 6.75, 1.35, 0.135),
            ("gemini-3.6-flash", 1.35, 6.75, 1.35, 0.135),
        ] { self.fast.insert(id.into(), mk(i, o, w, r)); }
        for id in ["gemini-3.1-pro", "gemini-3.1-pro-preview", "gemini-3.1-pro-preview-customtools"] {
            let mut p = mk(3.6, 21.6, 3.6, 0.36);
            p.long_context_threshold = 200_000.0;
            p.long_input = 7.2e-6; p.long_output = 32.4e-6;
            p.long_cache_create = 7.2e-6; p.long_cache_read = 0.72e-6;
            self.fast.insert(id.into(), p);
        }
    }

    fn ingest_legacy_fallbacks(&mut self) {
        let mk = |i: f64, o: f64, cc: f64, cr: f64| ModelPrice {
            input: i,
            output: o,
            cache_create: cc,
            cache_read: cr,
            ..Default::default()
        };
        let b: &[(&str, ModelPrice)] = &[
            ("claude-opus-4-7", mk(5e-6, 25e-6, 6.25e-6, 0.5e-6)),
            ("claude-opus-4-8", mk(5e-6, 25e-6, 6.25e-6, 0.5e-6)),
            ("claude-sonnet-4-5", mk(3e-6, 15e-6, 3.75e-6, 0.3e-6)),
            ("claude-sonnet-4-6", mk(3e-6, 15e-6, 3.75e-6, 0.3e-6)),
            ("claude-haiku-4-5", mk(1e-6, 5e-6, 1.25e-6, 0.1e-6)),
        ];
        for (id, price) in b {
            self.insert(id, price.clone());
        }
    }

    fn lookup(&self, model: &str) -> Option<&ModelPrice> {
        if let Some(p) = self.exact.get(model) {
            return Some(p);
        }
        let key = normalize_key(model);
        self.norm.get(&key).or_else(|| {
            // Dated OpenAI snapshots retain the same published family rate.
            let base = if key.is_ascii() && key.len() >= 11 && key.as_bytes()[key.len() - 11] == b'-'
                && key[key.len() - 10..].bytes().enumerate().all(|(i, c)|
                    if i == 4 || i == 7 { c == b'-' } else { c.is_ascii_digit() })
            { &key[..key.len() - 11] }
            else if key.is_ascii() && key.len() >= 9 && key.as_bytes()[key.len() - 9] == b'-'
                && key[key.len() - 8..].bytes().all(|c| c.is_ascii_digit())
            { &key[..key.len() - 9] } else { &key };
            self.norm.get(base)
        })
    }

    /// Exact-or-normalized cost in USD. None = no pricing data for this model.
    pub fn cost(
        &self,
        model: &str,
        input: f64,
        output: f64,
        cache_create: f64,
        cache_read: f64,
    ) -> Option<f64> {
        Some(self.lookup(model)?.cost(input, output, cache_create, cache_read))
    }

    #[allow(dead_code)]
    pub fn known(&self, model: &str) -> bool {
        self.lookup(model).is_some()
    }

    pub fn cost_at(&self, model: &str, input: f64, output: f64,
        cache_create: f64, cache_read: f64, timestamp_ms: i64) -> Option<f64> {
        let cost = self.cost(model, input, output, cache_create, cache_read)?;
        // Introductory Flash prices end at 2027-01-01 UTC. Apply the change to
        // the request date so refreshing prices cannot rewrite old usage.
        let flash = matches!(canonical_model_id(model).as_str(),
            "gemini-3.6-flash" | "gemini-3.7-flash" | "gemini-3.8-flash");
        Some(if flash && timestamp_ms >= 1_798_761_600_000 { cost * 2.0 } else { cost })
    }

    pub fn cost_at_tier(&self, model: &str, input: f64, output: f64,
        cache_create: f64, cache_read: f64, timestamp_ms: i64, tier: Option<&str>) -> Option<f64> {
        let tier = crate::billing::normalize_tier(tier.unwrap_or("standard"));
        if matches!(tier.as_str(), "" | "auto" | "standard") {
            return self.cost_at(model, input, output, cache_create, cache_read, timestamp_ms);
        }
        let id = undated_model_id(model);
        if tier == "ultrafast" {
            // March 1, 2027 00:00 Pacific = 08:00 UTC. These promotional
            // rates are attached to the record date, not the refresh date.
            let multiplier = match id.as_str() {
                "gpt-6.2-astra" | "gpt-6.2-sol" => if timestamp_ms < 1_803_888_000_000 { 1.5 } else { 3.0 },
                "gpt-6-astra" | "gpt-6.1-sol" => 3.0,
                _ => return None,
            };
            let p = self.fast.get(&id)?;
            return Some(p.cost(input, output, cache_create, cache_read) * multiplier);
        }
        // Anthropic Priority Tier is not the speed=fast feature. Unknown and
        // unsupported tiers remain unpriced instead of silently using Standard.
        if tier == "priority" && id.starts_with("claude-") { return None; }
        if !matches!(tier.as_str(), "fast" | "priority") { return None; }
        if matches!(id.as_str(), "gpt-5.5" | "gpt-5.4")
            && input + cache_create + cache_read > 272_000.0 { return None; }
        let p = self.fast.get(&id)?;
        let long = p.long_context_threshold > 0.0
            && input + cache_create + cache_read > p.long_context_threshold;
        if (cache_create > 0.0 && if long { p.long_cache_create } else { p.cache_create } == 0.0)
            || (cache_read > 0.0 && if long { p.long_cache_read } else { p.cache_read } == 0.0) { return None; }
        let cost = p.cost(input, output, cache_create, cache_read);
        let flash = matches!(id.as_str(), "gemini-3.6-flash" | "gemini-3.7-flash" | "gemini-3.8-flash");
        Some(if flash && timestamp_ms >= 1_798_761_600_000 { cost * 2.0 } else { cost })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_prices_openai_official_models_without_network() {
        let pricing = Pricing::builtin_only();

        let astra_standard = pricing
            .cost("gpt-6-astra", 100_000.0, 100_000.0, 0.0, 100_000.0)
            .unwrap();
        assert!((astra_standard - 6.1).abs() < 1e-9);

        let astra_long = pricing
            .cost("gpt-6-astra", 100_000.0, 100_000.0, 0.0, 200_000.0)
            .unwrap();
        assert!((astra_long - 9.9).abs() < 1e-9);

        let sol61_standard = pricing
            .cost("gpt-6.1-sol", 100_000.0, 100_000.0, 0.0, 100_000.0)
            .unwrap();
        assert!((sol61_standard - 1.21).abs() < 1e-9);
        let sol61_long = pricing
            .cost("gpt-6.1-sol", 100_000.0, 100_000.0, 0.0, 200_000.0)
            .unwrap();
        assert!((sol61_long - 1.94).abs() < 1e-9);

        let sol6_standard = pricing
            .cost("gpt-6-sol", 100_000.0, 100_000.0, 0.0, 100_000.0)
            .unwrap();
        assert!((sol6_standard - 1.22).abs() < 1e-9);
        let sol6_long = pricing
            .cost("gpt-6-sol", 100_000.0, 100_000.0, 0.0, 200_000.0)
            .unwrap();
        assert!((sol6_long - 1.98).abs() < 1e-9);

        let luna_standard = pricing
            .cost("gpt-6-luna", 100_000.0, 100_000.0, 0.0, 100_000.0)
            .unwrap();
        assert!((luna_standard - 0.061).abs() < 1e-9);
        let luna_long = pricing
            .cost("gpt-6-luna", 100_000.0, 100_000.0, 0.0, 200_000.0)
            .unwrap();
        assert!((luna_long - 0.099).abs() < 1e-9);

        let sol = pricing
            .cost(
                "gpt-5.6-sol",
                1_000_000.0,
                1_000_000.0,
                0.0,
                1_000_000.0,
            )
            .unwrap();
        assert!((sol - 56.0).abs() < 1e-9);

        let gpt55 = pricing
            .cost("gpt-5.5", 1_000_000.0, 1_000_000.0, 0.0, 1_000_000.0)
            .unwrap();
        assert!((gpt55 - 35.5).abs() < 1e-9);

        let codex = pricing
            .cost("gpt-5.3-codex", 1_000_000.0, 1_000_000.0, 0.0, 1_000_000.0)
            .unwrap();
        assert!((codex - 15.925).abs() < 1e-9);
    }
}
