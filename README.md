# TokenScope

Formerly CodexScope. Tracks local Codex and Google Antigravity usage with an All / Codex / Antigravity source selector for live, historical, and custom reports. Existing app identity, caches, and settings are preserved for upgrades.

Windows background queries invoke native CLI binaries attached to a headless pseudoconsole (ConPTY), avoiding console delegation flashes from Windows Terminal. Separate raw pipes preserve the query protocol without terminal escapes. Antigravity quota reads skip CLI self-updates only in the query's child environment, preventing updater terminals without changing the user's CLI configuration. Automatic quota refresh remains enabled every two minutes. Set `CODEX_BINARY` to a native `codex.exe` for a custom Codex installation.

Antigravity App / CLI records are read from `~/.gemini/antigravity/brain/` and `~/.gemini/antigravity-cli/brain/`. Full transcripts take precedence over their compact duplicate. Requests are deduplicated by session and step; uncached input, cached input, and output are counted separately. No token estimates are inferred from chat text.

Bundled Antigravity prices cover Gemini 4 Hydrogen / Neon / Carbon / Argon, Gemini 3.6 / 3.7 / 3.8 Flash, Gemini 3.1 Pro, Claude Sonnet / Opus 5.6, 5.5 and 5, Haiku 5.5, Fable / Mythos 5.2, 5.1 and 5, and Claude 4 models. Claude API IDs, dotted and underscored versions, and Thinking picker labels share the corresponding billing model. Price coverage does not imply availability of every model in Antigravity.

Standard API rates were checked against [Google](https://aistudio.google.com/docs/pricing) on 2026-12-13 and [Anthropic](https://platform.claude.com/docs/en/about-claude/pricing) on 2026-12-26. Claude uses separate input, output, cache-read and 5-minute cache-write rates; thinking is already included in output and is not counted twice. Haiku 5.5 tiers each complete prompt, including cache reads and writes, above 100K tokens; other Claude 4.6+ models use standard prices across their full context window. Gemini 3.1 Pro uses its 200K input threshold; the announced Flash price change applies to records from 2027-01-01 UTC. Unknown prices remain explicitly unpriced. Values estimate API token costs, not subscription bills; cache TTL, fast mode, regional routing and search charges absent from logs are not inferred.

Fast / Priority uses per-request `service_tier`, `serviceTier`, `speed`, `usage.speed` and explicit `fast_mode` metadata. Actual response metadata overrides request or turn settings, including Standard fallbacks. OpenAI Fast / Priority, Claude Fast and Gemini Priority have model-specific prices for input, output, cache and long context; OpenAI Ultrafast promotions use the request date. Anthropic Priority Tier is distinct from Fast. Reasoning effort, Thinking labels, Flash model names and current app settings do not imply historical Fast usage. Unsupported tier prices remain visibly unpriced; missing markers retain the Standard estimate. Upgrade backfills markers from available source logs while preserving cached records whose original logs are missing.

Codex also reads `feedback_tags` from `$CODEX_HOME/logs_*.sqlite` (default: `~/.codex`) in read-only mode. Exact thread and turn IDs associate requested `service_tier` values with usage events and backfill matching history when JSONL omits the tier. This is an API-equivalent estimate based on the requested turn tier, not a billing receipt; explicit response or request metadata in source logs takes precedence. Conflicting tiers within a turn remain unresolved, and feature-availability flags never enable Fast billing. Reads include committed WAL records, are incremental, launch no subprocesses and do not modify Codex data. Saved evidence survives diagnostic log rotation; temporarily unavailable databases are retried, and unmatched history retains its previous estimate.

Combined / Antigravity lifetime totals use local logs; the Codex account lifetime total is available in the Codex view. Quota and cost-per-percent calculations keep Codex and Antigravity model groups separate.

Antigravity quotas use the official `agy usage --json` command (CLI 1.5.22+) every two minutes without a Windows console. The small selector on the quota card offers Codex, Gemini weekly / five-hour, and Claude/GPT weekly / five-hour limits. Each limit has independent history and uses API-equivalent costs from its matching local model group. Only completed percentage points enter the historical average; the unfinished point is tracked separately. History begins when monitoring starts; failed queries preserve the previous cache rather than assuming 100%.

English · [中文](README-zh.md)

![TokenScope panel](docs/screenshot.png)

A menu-bar / system-tray app for macOS and Windows that shows local Codex token usage, estimated API value, model mix, tool-call activity, account usage stats, and current rate-limit state.

Stack: Tauri 2 + React + TypeScript (frontend) / Rust (data layer).

TokenScope is adapted from [HduSy/tokenscope](https://github.com/HduSy/tokenscope), which is an MIT-licensed dashboard for Claude CLI usage. This project keeps the original desktop shell and visual structure, then replaces the data layer with Codex-specific log parsing and account/rate-limit integrations.

## What It Does

- Shows today's combined local token count in the menu-bar tooltip / tray label
- Hour / Day / Week / Month / Year reports, earlier periods and custom time ranges
- Metrics: total tokens, input / cached input / output split, responses, threads, and estimated API value
- Breakdowns: tokens and API value by model, lifetime usage and period peaks with token / dollar units
- Expanded trend charts for responses, cost, Codex quota, sessions and period peaks
- Remaining Codex quota and API value per completed percentage point
- Heatmaps matching the selected period in a fixed area
- System/dark/light theme switcher
- Pin the panel above other windows
- macOS menu-bar popover positioning tuned for notched displays and multi-monitor setups

## Data Sources

| Purpose | Source |
| --- | --- |
| Token usage and tool calls | `~/.codex/sessions/**/rollout-*.jsonl` |
| Archived sessions | `~/.codex/archived_sessions/*.jsonl` |
| Antigravity App / CLI usage | `~/.gemini/antigravity/brain/` and `~/.gemini/antigravity-cli/brain/` |
| Model and reasoning effort | Latest `turn_context` in each rollout JSONL |
| Account usage summary | `codex app-server --stdio`, method `account/usage/read` |
| Rate-limit windows | `codex app-server --stdio`, method `account/rateLimits/read` |
| Manual reset-credit expiry | ChatGPT reset-credit endpoint using local Codex auth, when available |
| Model prices | Official OpenAI, Google and Anthropic snapshots, then `models.dev`, LiteLLM and the bundled snapshot |
| Local cache | `~/Library/Caches/codexscope/` on macOS |

TokenScope is read-only with respect to Codex session logs. It reads local JSONL files and Codex account metadata; it does not edit Codex configuration or session history.

## Key Processing

- Incremental ingest reads only appended bytes after the first scan and stores compact events in the app cache
- The parser tracks `session_meta` and `turn_context` so appended token events keep the correct session, model, and reasoning effort
- If an incremental read starts in the middle of a file, TokenScope seeds parser state by scanning the already-read prefix for the latest `turn_context`
- `codex` fallback labels are treated as unknown product-surface labels, not as model names
- Tool calls are extracted from `response_item` events such as `function_call`, `web_search_call`, `tool_search_call`, and other `*_call` records
- Day / Week / Month reports are calendar-based and compare against the previous matching period for token and value deltas
- Codex account lifetime totals are shown in the Codex view when available; period reports, heatmaps and combined totals use local logs
- Rate-limit data is cached separately so the dashboard can still display the last known state if a refresh fails

> API value is an estimate based on OpenAI's published API prices for known OpenAI/Codex models, with public third-party price tables used only as fallbacks. ChatGPT/Codex subscription billing and quota behavior may differ.

## Token Types & Cost Formula

Codex `token_count` events expose:

| Stage | Codex field | Display |
| --- | --- | --- |
| Input | `input_tokens - cached_input_tokens` | Input |
| Cache read | `cached_input_tokens` | Cached input |
| Output | `output_tokens` | Output |
| Reasoning output | `reasoning_output_tokens` | Informational; not added separately |

Tokens shown in the UI:

```text
total = input + cached_input + output
```

Estimated API value prioritizes official standard-processing rates and applies the published input-context threshold for models with long-context prices:

```text
value = input        * price.input
      + cache_read   * price.cache_read
      + output       * price.output
```

Codex records without a separate cache-write counter keep that bucket at zero; Antigravity cache-write counters are priced when provided. Batch, Flex, Priority, Fast/Ultrafast, data-residency and subscription billing can differ from standard API-equivalent values.

## Install

See [GitHub Releases](https://github.com/udiandianis/CodexScope/releases) for packaged installers, or build locally from source.

### macOS

```bash
pnpm install
pnpm tauri build
open src-tauri/target/release/bundle/macos/TokenScope.app
```

If macOS blocks the unsigned build, run:

```bash
xattr -cr src-tauri/target/release/bundle/macos/TokenScope.app
open src-tauri/target/release/bundle/macos/TokenScope.app
```

### Windows

```bash
pnpm install
pnpm tauri build
```

The NSIS installer is written under `src-tauri/target/release/bundle/nsis/`.

## Develop

```bash
pnpm install
pnpm tauri dev
```

Frontend-only preview, using a real-data snapshot:

```bash
cd src-tauri
cargo run --example dump > ../public/dev-dashboard.json
cd ..
pnpm dev
```

## Build

```bash
pnpm build
pnpm tauri build
```

Release artifacts are written under `src-tauri/target/release/bundle/`.

## Structure

```text
src/                       React frontend
  data.ts                  types + Tauri bridge + theme + formatting
  charts.tsx               chart primitives
  App.tsx                  main panel
src-tauri/src/
  store.rs                 incremental Codex rollout JSONL ingest
  parser.rs                Day / Week / Month aggregation + profile stats
  account_usage.rs         Codex app-server and reset-credit refresh
  pricing.rs               OpenAI API price overrides + models.dev / LiteLLM fallback costing
  model.rs                 data structures returned to the frontend
  lib.rs                   Tauri commands + menu-bar tray / popover behavior
```

## Attribution & License

TokenScope is based on [HduSy/tokenscope](https://github.com/HduSy/tokenscope). The original project is licensed under the MIT License, and its copyright notice is preserved in [LICENSE](LICENSE).

This adaptation changes the product target from Claude CLI usage to Codex usage, adds Codex account/rate-limit integrations, updates the UI labels and icons, and keeps the source available under the same MIT terms. See [NOTICE](NOTICE) for the attribution note.

## Community

- Contributions: [CONTRIBUTING.md](CONTRIBUTING.md)
- Security reports: [SECURITY.md](SECURITY.md)
- Code of conduct: [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md)
