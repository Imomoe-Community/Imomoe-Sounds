# Architecture and Design / 架构与设计

[简体中文](#简体中文) | [English](#english)

---

## 简体中文

`imomoe_sounds` 通过 S2SDK 接入游戏事件、聊天命令和资源清单；只在游戏线程调用引擎。外部 ABI、事件、指令和生命周期入口均捕获 Rust panic。

---

### 播放请求如何变成一次发声

```mermaid
flowchart TD
    In["游戏事件或 Plugify cue"] --> Choose["匹配事件候选和空间/世界分类"]
    Choose --> Audience["确定玩家、阵营或全服受众"]
    Audience --> Filter["应用距离和个人播报开关"]
    Filter --> Clip["每次触发只选一条可用音轨"]
    Clip --> Emit["向符合条件的听众发声"]
    Emit --> Track["记录可停止音轨的实际事件名"]
```

`round_prestart` 清理上一回合可中断播报并重置第一滴血、连杀时间窗（`combo`）、每名玩家本条命的爆头击杀次数（`headshot_streak`）及同 Tick 缓存队列；正式局连杀（`streak`）按生命计数，不按回合或阵营重置。热身击杀使用独立战斗状态，不会带入正式局，热身仍可正常播报。阵亡与断线移除对应槽位计数；已埋 C4 造成的无归属死亡不会误播自杀。

同一击杀者或误杀者在同 Tick 产生的多次死亡事件先进入批次队列并在下一帧 `OnGameFrame` 结算，按 `first_blood` → `combo.N`（最大 N 优先）→ `streak.N`（最大 N 优先）→ `streak_shutdown` → `weapons.<name>` → `headshot_streak.N`（最大 N 优先）→ `headshot` → `kill` → `teamkill` 排序候选。ConVar `imomoe_sounds_exclusive`（默认 `1`）控制互斥策略：`1` 时每批次仅播优先级最高的一条可用候选；`0` 时按维度（`FirstBlood`、`Combo`、`Streak`、`StreakShutdown`、`Weapon(name)`、`Headshot`、`Kill`、`Teamkill`）各自至多播一条。无论是否互斥，全部计数照常推进。

每组候选使用同一套选曲规则：跳过未配置或资源不可用的候选，遇到显式空列表则停止组选曲。分层时，一个维度静音或没有听众不影响其他维度。

选择结果在同一次触发中共享；个人设置只决定是否接收，不改变选中的曲目。全服受众包括真人观察者与 CSTV；T/CT 阵营的假客户端不参与。空间播报对存活玩家按本人位置限距，对阵亡玩家和观察者仅在第一人称观战时按当前目标位置限距；漫游、追踪视角和无效目标不接收。观察服务 Schema 偏移每张地图验证并缓存。非空间 2D 战术提示（`funrounds.tactical.*` 且 `spatial: false`）可通过 `BroadcastCue` 向全服或阵营广播并绕过 `!sound` 静音；3D 空间战术提示则通过 `PlaySpatialCue` 从有效实体句柄发声。玩家执行 `!sound` 静音或 `!stop` 时，通过 `CMsgSosStopSoundEventHash` 仅对该玩家立即停止已记录的非战术音轨。

`player_connect_full` 跳过 BOT 并按 `join_server` 的 actor/all 受众及个人偏好播报。自动触发的 `round_start`、`freeze_end` 和 `round_end` 没有事件本人，配置为 `actor` 时仍向符合收听条件的全服听众播报；定向调用 `PlayCue` 仍只发给指定玩家。`round_end` 按 winner 选择 CT、T；无胜方且 reason 为 Draw（10）时选平局键，GameStart 等其他原因使用公共 `round_end`。结果键未配置或资源均不可用时也使用公共键，显式空列表保持静音。裁剪的 S2SDK 若缺少 `GetEventInt`，启动时记录提示并沿用公共键；其他播报仍可用。

Sounds 将普通 `round_start` 播报延到下一帧；下游玩法插件可通过 `BroadcastRoundStartCue` 提交模式开局 BGM。同 tick 成功发出模式 BGM 时跳过默认播报；曲目不可用或没有成功发出时保留默认播报。通用 `BroadcastCue` 不参与这项裁决。

---

### 资源和状态生命周期

| 状态 | 管理方式 |
| --- | --- |
| Workshop 可用资产 | 每次构建地图资源清单时确认物品在 `s2_extra_addons` 中，并用 `ReadFileVPK` 读到非空的编译文件后才调用 `Precache`。读不到事件表时跳过该包的自定义音轨；读不到某条音效时只跳过引用它的音轨。换图后重新判断。 |
| 顺序游标 | `sequential` 按 Cue 维护全局游标；`actor_sequential` 按玩家连接代次或实体句柄维护独立游标。阵亡所在 Tick 的播报结算后清理阵亡者的游标；断线立即使原连接不再接收定向播报，已入队的全服播报仍用旧游标结算，复用槽位的玩家从首条开始。实体删除清理对应游标，换图清空全部游标。 |
| 播报个人偏好 | 以 SteamID64 为键，记录相对服务端默认值的差异。`!sound` 切换时在同目录临时写入并原子替换；失败时告知玩家只对本次会话生效。读到损坏文件时保留原件。 |
| 空间音轨 | 每个完整实体句柄与实际事件名只归最近发声的 cue 所有；只有当前所有者能重播时停止旧音轨或通过 `StopCue` 停止。删除实体或换图时丢弃记录，清理阶段会尝试停止全部音轨。 |
| 可中断世界音轨 | 记录实际事件名，`round_prestart` 时停止，清理阶段会尝试停止全部音轨。若两个世界 cue 共用事件名，Source 2 会一起停止；给需要独立停止的 BGM 分配独立事件名。 |

插件启动中途失败时会回滚已登记的回调、事件和命令。若清理时某项注销失败，保留该项登记并返回包含失败项的错误，供仍在进程内的后续清理调用重试；这只描述插件回调的行为，不代表 Plugify 宿主会因此取消卸载或自动重试。即使有登记未移除，也关闭正常回调和导出入口、停止播放并尝试保存偏好。

下游玩法插件负责规则、实体身份与触发时机；`imomoe_sounds` 仅负责选曲、声源、距离过滤、个人偏好与停止控制。导出方法契约见 [README](../README.zh-CN.md#plugify-api)。

---

## English

`imomoe_sounds` integrates with game events, chat commands, and resource manifests through S2SDK on the game thread only. All external ABI, event, command, and lifecycle entry points catch Rust panics.

---

### Request Flow

```mermaid
flowchart TD
    In["Game Event or Plugify Cue"] --> Choose["Match Cue Pool & Spatial/World Category"]
    Choose --> Audience["Resolve Player, Team, or All Audience"]
    Audience --> Filter["Apply Distance Cap & Personal !sound Filter"]
    Filter --> Clip["Select One Available Clip per Trigger"]
    Clip --> Emit["Emit to Eligible Listeners"]
    Emit --> Track["Track Actual Clip Name for Stoppable Cues"]
```

- `round_prestart` stops interruptible tracks from the prior round and resets `first_blood`, `combo`, each player's headshot kill count for the current life (`headshot_streak`), and per-tick queues; live-match `streak` persists across rounds/side swaps until death or disconnect. Warmup uses isolated state.
- Multiple deaths from the same attacker in one tick queue and resolve on the next `OnGameFrame`, ordered by `first_blood` → `combo.N` → `streak.N` → `streak_shutdown` → `weapons.<name>` → `headshot_streak.N` → `headshot` → `kill` → `teamkill`. ConVar `imomoe_sounds_exclusive` (`1` default) emits only the top candidate; `0` emits up to one per dimension; all counters advance in both modes.
- Each group of candidates skips missing or unavailable entries and stops at an explicit empty playlist. In layered mode, silence or no eligible listeners in one dimension does not affect the others.
- Global broadcasts include human spectators and CSTV while excluding T/CT bots. Non-spatial 2D tactical cues (`funrounds.tactical.*` with `spatial: false`) can be broadcast via `BroadcastCue` and bypass `!sound` mute; 3D positional cues emit via `PlaySpatialCue` and require a living player position or a first-person observer target. Muting via `!sound` or running `!stop` immediately stops tracked non-tactical tracks for that client only via `CMsgSosStopSoundEventHash`.
- Automatic `round_start`, `freeze_end`, and `round_end` use the all audience even with `"audience": "actor"` because these events have no actor. `PlayCue` still targets only the specified player.
- `round_start` defers one frame so `BroadcastRoundStartCue` can suppress the default track if a mode BGM emits on that tick.
- `round_end` tries the specific result cue before the common one, using the same missing, unavailable, and explicit mute rules.

---

### Resource & State Lifecycle

| State | Management |
| --- | --- |
| Workshop assets | On each map manifest, check that the item is in `s2_extra_addons` and use `ReadFileVPK` to read each compiled file before calling `Precache`. A missing or empty event table disables the pack’s custom clips; a missing or empty sound disables only clips that use it. |
| Sequence Cursors | `sequential` tracks global cursors; `actor_sequential` tracks per-connection or per-entity cursors. Death resets the victim's cursor after that tick's cues settle. Disconnect invalidates the private audience immediately: queued broadcasts use the old connection's cursor, and the next occupant starts fresh. Entity deletion clears its cursors; map changes clear all cursors. |
| Personal Preferences | Keyed by SteamID64, storing only differences from `enabled_by_default`, written atomically via same-directory temp replacement. |
| Spatial Cues | Each full entity handle and emitted event name belongs to the most recent cue that emitted it. Only that cue can stop the track on replay or via `StopCue`. Entity deletion and map changes drop the records; cleanup attempts to stop all tracks. |
| Interruptible World Cues | Tracks actual emitted event names and stops them on `round_prestart`; cleanup attempts to stop all tracks. |

If startup fails after registering resources, the plugin rolls back registrations it has tracked. If cleanup cannot unregister a resource, it retains that registration and returns an error naming the failure so a later in-process cleanup call can retry. This describes the plugin callback only; it does not imply that the Plugify host cancels unloading or retries automatically. Cleanup disables callbacks and exports, stops playback, and attempts to save preferences even when a registration remains.

Downstream gameplay plugins own rules, entity identity, and trigger timing; `imomoe_sounds` owns clip selection, emission, distance filtering, personal preferences, and stopping. See [README](../README.md#plugify-api) for the exported ABI.
