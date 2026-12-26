# TokenScope

[English](README.md) · 中文

![TokenScope 面板](docs/screenshot.png)

TokenScope 是一个 macOS 菜单栏 / Windows 系统托盘应用，用来查看本机 Codex 和 Google Antigravity 的 Token 用量、API 等值费用及模型分布。面板支持“全部 / Codex / Antigravity”来源切换，适用于实时、历史和自定义时间段统计。

原名 CodexScope。为兼容升级，应用标识、缓存目录及设置键仍沿用旧名称，历史记录无需迁移。“全部”和 Antigravity 的累计值来自本机日志，Codex 的账户累计仍来自账户接口。

Windows 后台查询直接执行原生 CLI，并连接无窗口的伪终端（ConPTY），避免 Windows Terminal 接管控制台时闪窗。查询协议使用独立原始管道，不混入终端转义序列；Antigravity 只读查询单独跳过 CLI 自更新，避免额外拉起更新终端，不修改用户的 CLI 配置。自动额度查询仍每两分钟运行一次。自定义 Codex 安装可通过 `CODEX_BINARY` 指向原生 `codex.exe`。

Antigravity 额度通过官方 `agy usage --json` 读取（CLI 1.5.22 或更新版本），每两分钟后台刷新，Windows 查询不弹出控制台。额度卡片右侧的小箭头可选择 Codex、Gemini 周 / 5 小时、Claude/GPT 周 / 5 小时。每组独立保存额度历史，只用该来源、该模型组的本机 API 等值费用计算“已完成 1% 均值”；当前未完成部分单独累计，不计入均值分母。额度趋势沿用时 / 日 / 周 / 月 / 年及自定义区间。首次接入之前的额度历史不可恢复，接口不可用时保留上次结果，不假设为 100%。

Antigravity App 日志读取 `~/.gemini/antigravity/brain/*/.system_generated/logs/transcript_full.jsonl`，CLI 日志读取 `~/.gemini/antigravity-cli/brain/`。完整日志存在时跳过重复的 `transcript.jsonl`；按会话和 step 去重，保留输入、缓存、输出（已含思考）Token 的原始计数。只有旧版聊天文本而没有用量字段的记录不会被猜测计费。

内置 Antigravity 模型价格覆盖 Gemini 4 Hydrogen / Neon / Carbon / Argon、Gemini 3.6 / 3.7 / 3.8 Flash、Gemini 3.1 Pro，以及 Claude Sonnet / Opus 5.6、5.5、5，Haiku 5.5，Fable / Mythos 5.2、5.1、5 和 Claude 4 系列。Claude 的 API ID、点号版本、下划线版本和 Thinking 显示名会映射到同一计费模型；价格覆盖不代表这些模型在 Antigravity 中均已开放。

采用 [Google](https://aistudio.google.com/docs/pricing)（核对于 2026-12-13）和 [Anthropic](https://platform.claude.com/docs/en/about-claude/pricing)（核对于 2026-12-26）公布的标准 API 美元价格。Claude 区分普通输入、输出、缓存读取及 5 分钟缓存写入；思考 Token 已包含在输出中，不重复计费。Haiku 5.5 按单次完整输入（含缓存读写）是否超过 100K 分档，其他 Claude 4.6 及更新模型在完整上下文内采用标准价。Gemini 3.1 Pro 按单次完整输入是否超过 200K 使用对应价格，Flash 在 2027-01-01 起按已公布的新价计算新记录。未公开价格的模型明确标记为费用未知。此处是 API 等值估算，不是 Antigravity 订阅账单；日志未提供的缓存 TTL、加速模式、区域、搜索等附加信息不作推算。

Fast / Priority 逐条读取日志中的 `service_tier`、`serviceTier`、`speed`、`usage.speed` 及明确的 `fast_mode` 标记，响应实际档位优先于请求或回合设置；回退到 Standard 的请求按标准价计算。OpenAI Fast / Priority、Claude Fast、Gemini Priority 分别使用对应模型的公开价格，输入、输出、缓存及长上下文分别计算；不把 Thinking、High、Flash 或当前客户端设置当作历史 Fast 标记。OpenAI Ultrafast 按请求日期应用已公布的促销截止规则。Anthropic Priority Tier 与 Fast 不混同。缺少相应档位价格的请求不计入已知费用，并在面板提示；缺少标记时保留标准价估算。升级会从仍存在的原始日志回填历史标记，不删除缺失原日志的缓存记录。

Codex 还会只读查询 `$CODEX_HOME/logs_*.sqlite`（默认 `~/.codex`）的 `feedback_tags`，按会话 ID 与回合 ID 精确关联 `service_tier`，补充 JSONL 缺少的档位并回填可匹配的历史费用。诊断库中的档位是该回合的请求档位，仍属于 API 等值估算；源日志中明确的响应或请求档位优先。同一回合存在冲突档位时不推断，功能可用开关不作为 Fast 依据。增量读取包含 WAL 中的已提交记录，不启动外部进程、不修改 Codex 数据；已保存的匹配结果在诊断日志轮换后保留，数据库暂不可读时下次重试，无法关联的历史记录维持原估算。

技术栈：Tauri 2 + React + TypeScript 前端，Rust 数据层。

TokenScope 基于 MIT 协议的 [HduSy/tokenscope](https://github.com/HduSy/tokenscope) 改编。原项目面向 Claude CLI 用量分析；本项目保留它的桌面应用结构和面板视觉结构，把数据层替换为 Codex rollout 日志解析和 Codex 账号 / rate limit 数据读取。

## 功能

- 在菜单栏 tooltip / 托盘标签中展示本机今日全部来源的 Token 用量
- 点击打开面板，支持时 / 日 / 周 / 月 / 年、前后阶段及自定义时间段
- 展示 total tokens、input / cached input / output 拆分、responses、threads、API 等效价值估算
- 展示模型 Token 分布、按模型估算费用、累计用量和可切换 Token / 金额的阶段峰值
- 响应次数、费用、Codex 额度、会话数和阶段峰值支持展开详细趋势图
- 展示 Codex 剩余额度及已完成 1% 的平均 API 等值费用
- 显示与所选统计周期对应的固定区域热力图
- 支持 System / Dark / Light 主题切换
- 支持面板置顶
- 针对 macOS 刘海屏和多显示器场景优化菜单栏弹窗定位

## 数据源

| 用途 | 来源 |
| --- | --- |
| Token 和工具调用 | `~/.codex/sessions/**/rollout-*.jsonl` |
| 已归档会话 | `~/.codex/archived_sessions/*.jsonl` |
| Antigravity App / CLI 用量 | `~/.gemini/antigravity/brain/` 与 `~/.gemini/antigravity-cli/brain/` |
| 模型和 reasoning effort | rollout JSONL 中最近的 `turn_context` |
| 账号用量概览 | `codex app-server --stdio` 的 `account/usage/read` |
| rate-limit 窗口 | `codex app-server --stdio` 的 `account/rateLimits/read` |
| 手动 reset credit 到期时间 | 可用时使用本机 Codex auth 读取 ChatGPT reset-credit 接口 |
| 模型价格 | OpenAI、Google、Anthropic 官方公开 API 价格快照，再兜底 `models.dev`、LiteLLM 和内置快照 |
| 本地缓存 | macOS 下 `~/Library/Caches/codexscope/` |

TokenScope 对 Codex 会话日志只读。它读取本地 JSONL 和 Codex 账号元数据，不修改 Codex 配置或会话历史。

## 核心处理逻辑

- 首次扫描后采用增量读取，只处理 JSONL 新追加的字节，并把压缩后的事件写入 app 缓存
- 解析器跟踪 `session_meta` 和 `turn_context`，让后续 token 事件继承正确的 session、model 和 reasoning effort
- 如果增量读取从文件中间开始，会先回扫已读前缀，找最近的 `turn_context` 作为状态种子，避免把活跃会话的新 token 误归为 unknown
- `codex` 这种产品面 fallback 不会当作模型名展示；缺失模型会明确归为 unknown
- 工具调用来自 `response_item` 中的 `function_call`、`web_search_call`、`tool_search_call` 和其他 `*_call` 事件
- Day / Week / Month 按自然日、自然周、自然月聚合，并与上一对应周期比较 token 和价值变化
- Codex 来源可展示账户接口的累计用量；各周期、热力图和全部来源累计值均按本机日志统计
- rate-limit 单独缓存，刷新失败时仍能展示上一次可用状态

> API value 对已公开价格的 OpenAI/Codex 模型优先使用 OpenAI 官方 API 价格估算；第三方公开价格表只作为兜底。它不等于 ChatGPT/Codex 订阅账单或 quota 规则。

## Token 类型与估算公式

Codex `token_count` 事件包含：

| 阶段 | Codex 字段 | UI 展示 |
| --- | --- | --- |
| 输入 | `input_tokens - cached_input_tokens` | Input |
| 缓存命中 | `cached_input_tokens` | Cached input |
| 输出 | `output_tokens` | Output |
| 推理输出 | `reasoning_output_tokens` | 信息字段，不重复加总 |

UI 中展示的总量：

```text
total = input + cached_input + output
```

API 等效价值估算优先匹配模型的官方标准处理价格；支持的模型超过单次输入上下文阈值时使用对应长上下文价格：

```text
value = input        * price.input
      + cache_read   * price.cache_read
      + output       * price.output
```

Codex 日志未单独暴露 cache write 时该项保持为 0；Antigravity 日志提供缓存写入计数时按对应价格计入。Batch、Flex、Priority、Fast/Ultrafast、数据驻留加价和订阅账单可能与标准 API 等值估算不同。

## 安装

Windows 安装包在 [GitHub Releases](https://github.com/udiandianis/CodexScope/releases) 发布，也可从源码本地构建。

### macOS

```bash
pnpm install
pnpm tauri build
open src-tauri/target/release/bundle/macos/TokenScope.app
```

如果 macOS 拦截未签名构建：

```bash
xattr -cr src-tauri/target/release/bundle/macos/TokenScope.app
open src-tauri/target/release/bundle/macos/TokenScope.app
```

### Windows

```bash
pnpm install
pnpm tauri build
```

NSIS 安装包会输出到 `src-tauri/target/release/bundle/nsis/`。

## 开发

```bash
pnpm install
pnpm tauri dev
```

仅前端预览，使用实机数据快照：

```bash
cd src-tauri
cargo run --example dump > ../public/dev-dashboard.json
cd ..
pnpm dev
```

## 构建

```bash
pnpm build
pnpm tauri build
```

产物输出在 `src-tauri/target/release/bundle/`。

## 目录结构

```text
src/                       React 前端
  data.ts                  类型、Tauri bridge、主题和格式化
  charts.tsx               图表组件
  App.tsx                  主面板
src-tauri/src/
  store.rs                 增量读取 Codex rollout JSONL
  parser.rs                Day / Week / Month 聚合和 profile stats
  account_usage.rs         Codex app-server 与 reset-credit 刷新
  pricing.rs               OpenAI API 价格优先覆盖 + models.dev / LiteLLM 兜底估算
  model.rs                 返回前端的数据结构
  lib.rs                   Tauri 命令、菜单栏托盘和弹窗行为
```

## 改编声明与许可证

TokenScope 基于 [HduSy/tokenscope](https://github.com/HduSy/tokenscope) 改编。原项目采用 MIT License，原版权声明保留在 [LICENSE](LICENSE)。

本改编版把产品目标从 Claude CLI 用量分析改为 Codex 用量分析，增加了 Codex 账号 / rate-limit 数据读取，更新了 UI 文案、图标和数据语义，并继续按 MIT 协议公开。详见 [NOTICE](NOTICE)。

## 社区

- 贡献指南：[CONTRIBUTING.md](CONTRIBUTING.md)
- 安全报告：[SECURITY.md](SECURITY.md)
- 行为准则：[CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md)
