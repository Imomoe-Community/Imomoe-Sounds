# Changelog / 更新日志

All notable changes to this project will be documented in this file.
本项目的所有重要变更均记录在此文件中。

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [0.2.1] - 2026-12-01

### 简体中文

- `headshot_streak.N` 表示本回合本条命的第 N 次爆头击杀，普通击杀不清零。同一 tick 内先获得击杀、随后阵亡或断线，不会丢掉已经排队的全服播报。
- 自动开局、冻结结束和公共回合结束没有事件本人；即使配置为 `actor`，现在也会向全服未静音的听众播报。显式空播放列表仍保持静音。
- 修正 `!sound` 聊天回复的可选前缀及 Workshop 资源路径处理；启动只完成一部分时会回滚，清理一项失败不会跳过其余项。

### English

- `headshot_streak.N` counts a player's Nth headshot kill in the current life and round. Other kills do not reset it. A same-tick death or disconnect no longer drops a broadcast already earned by the player.
- Automatic round start, freeze end, and shared round end cues reach all unmuted listeners even with an `actor` audience. An explicitly empty playlist stays silent.
- Fixed optional prefixes in `!sound` chat replies and Workshop resource paths. Partial startup is rolled back, and a cleanup failure does not skip the remaining work.

---

## [0.2.0] - 2026-11-21

### 简体中文

- **多维度战斗与回合事件播报**：支持 `first_blood`、`combo.<N>`（基于 `combo_window_seconds` 的限时连杀）、`streak.<N>`、`streak_shutdown`（可配置 `shutdown_min_streak`）、`weapons.<name>` 动态武器映射、`headshot_streak.<N>`（本回合本条命的第 N 次爆头击杀，未配置对应次数时回退通用 `headshot`）、`kill`、`teamkill`、`suicide`、`round_start`、`freeze_end`、`round_end`（含 `round_end.ct` / `t` / `draw` 分结果路由）、`mvp` 与 `join_server`。
- **播放策略与击杀互斥开关**：`order` 支持 `sequential`（全服同图按序）、`actor_sequential`（按玩家槽位或发声实体独立按序）与 `random`；新增运行时 ConVar `imomoe_sounds_exclusive`（默认 `1`），支持同 Tick 多候选按优先级互斥单播或按维度叠加播报，且两种模式下连杀与爆头计数均正常推进。
- **JSONC 配置与 Schema 校验**：支持带注释与尾随逗号的 `configs/imomoe_sounds/sounds.jsonc`，配套提供 [sounds.schema.json](configs/imomoe_sounds/schemas/sounds.schema.json) 与 CS2 原生 / Workshop 示例配置。
- **Workshop 公共分发与预缓存**：通过 S2SDK `s2_extra_addons` 公共分发自定义音效包，在构建地图 Manifest 时逐图通过 `ReadFileVPK` 校验并全量 `Precache`。
- **玩家 `!sound` 偏好与聊天前缀集成**：支持中英文客户端自适应提示、基于 SteamID64 的增量原子写盘持久化，全服广播兼容观察者与 CSTV；可选集成 `imomoe_chat_prefix`（通过 `chat_prefix_marker` 注入前缀）。
- **Plugify 跨插件 ABI**：导出 `PlayCue`、`BroadcastCue`、`BroadcastRoundStartCue`、`PlaySpatialCue`、`StopCue` 与 `HasTacticalCue`，支持 3D 空间战术提示（按 `distance` 限距且不受 `!sound` 静音影响）与可中断模式 BGM。

### English

- **Multi-Dimensional Combat & Round Cues**: Added `first_blood`, `combo.<N>` (`combo_window_seconds`), `streak.<N>`, `streak_shutdown` (`shutdown_min_streak`), dynamic `weapons.<name>`, `headshot_streak.<N>` (the Nth headshot kill in the same life and round, with `headshot` fallback), `kill`, `teamkill`, `suicide`, `round_start`, `freeze_end`, `round_end` (`round_end.ct` / `t` / `draw` routing), `mvp`, and `join_server`.
- **Playback Order & Exclusive ConVar**: Added `sequential`, `actor_sequential`, and `random` clip orders, plus runtime ConVar `imomoe_sounds_exclusive` (default `1`) switching between highest-priority exclusive kill cues and per-dimension announcements while advancing all counters in both modes.
- **JSONC & Schema Validation**: Added `configs/imomoe_sounds/sounds.jsonc` with comments/trailing commas, [sounds.schema.json](configs/imomoe_sounds/schemas/sounds.schema.json), and CS2/Workshop example presets.
- **Public Workshop Distribution & Precaching**: Added `s2_extra_addons` distribution with per-map `ReadFileVPK` validation and full `Precache` during `OnBuildGameSessionManifest`.
- **Player `!sound` Preferences & Chat Prefix**: Added localized client replies, atomic SteamID64 preference persistence, spectator/CSTV broadcast support, and optional `imomoe_chat_prefix` integration via `chat_prefix_marker`.
- **Plugify Cross-Plugin ABI**: Exported `PlayCue`, `BroadcastCue`, `BroadcastRoundStartCue`, `PlaySpatialCue`, `StopCue`, and `HasTacticalCue` supporting 3D tactical cues and interruptible mode BGM.
