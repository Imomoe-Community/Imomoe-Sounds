# FunRounds 联动配置说明 / FunRounds Integration

[简体中文](#简体中文) | [English](#english)

---

## 简体中文

本文档说明 `imomoe_sounds` 与 `funrounds` 的配置对接契约。游戏规则与触发时机由 FunRounds 控制，`imomoe_sounds` 仅按当前配置选曲与发声，不会因曲目缺失或未加载音效插件而阻断玩法。

---

### FunRounds 玩法侧联动与前缀配置

- **模式开局 BGM**：在 FunRounds 的 JSONC 模式对象中写 `"round_bgm_cue": "funrounds.flavor.knife_round_start"`；要让多个模式共用它，就把这一项放在主配置的 `defaults` 对象中。单个模式可用 `"round_bgm_cue": false` 清除继承。对应的 Sounds 曲目必须是非空间音轨。同一 Tick 内模式 BGM 真正发出才会取代 `announcements.round_start`。
- **幽灵呼吸**：在模式的 `visual.ghost` 对象中设置 `breath_interval`（秒，`0` 关闭呼吸）和 `breath_distance`。距离取玩法与 Sounds 曲目中已设置上限的较小值；玩法侧设为 `0` 表示只用曲目自身的距离设置。
- **聊天前缀**：设置 `chat_prefix_marker`（如 `"<prefix>"`）后，`!sound` 和 `!stop` 在聊天中使用 `imomoe_chat_prefix` 提供的前缀。未设置、前缀不可用或从玩家控制台执行 `sound` / `stop` 时，只显示正文。
- **单人即时停音（`!sound` / `!stop`）**：玩家执行 `!sound` 关闭播报时会立刻经 `CMsgSosStopSoundEventHash` 仅对该玩家停止当前已记录的非战术音效/音乐；玩家也可执行 `!stop` 一次性停掉当前正在播放的非战术音效/音乐而不修改 `!sound` 偏好。

---

### Cue 配置映射

`clips` 可混用 CS2 内置事件与在 `workshop.resources` 中登记的自定义事件，支持 `sequential` / `actor_sequential` / `random` 与空列表静音：

```jsonc
"chrono_teleport": {
  "spatial": true,
  "order": "sequential",
  "clips": ["UI.CoinLevelUp", "Custom.Teleport"]
}
```

#### FunRounds 战术键（`funrounds.tactical.*`）

在 `sounds.jsonc` 的 `funrounds.tactical` 对象中填入玩法实际发出的短键名。空间定位音效设置 `"spatial": true`；全图 2D 战术广播（如核弹警报 `nuke_warning` / `nuke_explosion`）可设置 `"spatial": false`。战术音效绕过 `!sound` 个人静音控制（且须保持 `audience: "all"`、`interruptible: false`）。以下是常用触发点；只添加一个新键不会让玩法主动播放它。

| 战术键 | 触发场景 |
| --- | --- |
| `ghost_breath` | 幽灵呼吸 |
| `suicide_warning`、`suicide_explosion` | 自爆倒计时警告、自爆爆炸 |
| `chrono_teleport` | Zeus 空间传送落地 |
| `chrono_stasis_lock`、`chrono_stasis_kill` | 引导抹消锁定、成功击杀 |
| `grapple_attach`、`grapple_release` | 抓钩挂接、释放 |
| `explosive_bullet` | 爆炸子弹爆炸 |
| `chicken_eat_heal`、`chicken_eat_overfull`、`chicken_eat_fatal`、`chicken_eat_switch` | 吃鸡回血、吃撑受伤、吃撑致死、触发自爆开关 |
| `chicken_explosion`、`chicken_revenge` | 杀鸡爆炸、普通鸡复仇反伤 |
| `c4_revenge_spawn`、`c4_revenge_explosion`、`c4_revenge_retire` | C4 复仇鸡出场、爆炸、击杀后隐退 |
| `chicken_idle`、`chicken_panic` | 变鸡待机、受惊 |
| `wood_build_toggle`、`wood_build_place`、`wood_build_complete` | 切换蓝图、放置、完工 |
| `parry_block`、`parry_deflect`、`parry_fumble` | 刀格挡、反弹、失手 |
| `nuke_warning`、`nuke_explosion` | 战术核弹警告、引爆（支持 `spatial: false` 全图 2D 战术广播或 `spatial: true` 空间定位） |
| `weapon_charge_start`、`weapon_charge_fire` | 武器蓄力、击发的默认音效；玩法可指定其他 Cue |

#### 受 `!sound` 控制的联动与播报键

胜负结果的点号是键名的一部分：在 `announcements` 对象中写 `"round_end.ct": { "clips": [] }`，即可让 CT 胜利静音而不影响其他结果。

| 配置键 | 触发与受众说明 |
| --- | --- |
| `announcements.combo.<N>` | `combo_window_seconds`（默认 `2.0`，`0` 关闭）时间窗内连续敌对击杀；支持 `audience` 为 `all` 或 `actor` |
| `announcements.headshot_streak.<N>` | 本回合本条命的第 N 次爆头击杀。普通击杀不中断计数；阵亡、换回合或断线时重置。未配该档时回退到 `headshot` |
| `announcements.join_server` | 真人完成连接（跳过 BOT）；`audience` 可选 `actor` 或 `all` |
| `announcements.round_end.ct`、`round_end.t`、`round_end.draw` | CT 胜、T 胜或无胜方且 reason 为 Draw（10）；受众固定为 `all` |
| `announcements.round_end` | 结果键未配置，或其音轨在本图均不可用时，播放公共曲目；结果键显式设为 `"clips": []` 则保持静音 |
| `funrounds.flavor.player_blind` | 被致盲玩家；必须为非空间音轨 |
| `funrounds.flavor.regeneration` | 受到回血效果的玩家；必须为非空间音轨 |
| `funrounds.flavor.<名称>` | 由模式 `round_bgm_cue` 指定的开局 BGM |

> [!TIP]
> 战斗播报可通过 ConVar `imomoe_sounds_exclusive`（默认 `1`）控制互斥策略：`1` 时单次或同 Tick 合并击杀只播优先级最高的一条，`0` 时按维度叠加播报，且连杀与爆头计数在两种模式下均正常推进。

> [!NOTE]
> `round_end.*` 结果路由依赖 S2SDK 的 `GetEventInt` 导出（见 [bindings/s2sdk.pplugin](../bindings/s2sdk.pplugin)）。若运行在缺少该导出的裁剪版 provider 上，启动日志会记录警告并回退至公共 `round_end`。

---

## English

This document defines the configuration contract between `imomoe_sounds` and `funrounds`. FunRounds owns gameplay rules and timing; `imomoe_sounds` selects and emits audio without blocking gameplay if cues are missing or the plugin is absent.

---

### Mode BGM, Breathing & Prefix Settings

- **Opening mode BGM**: Put `"round_bgm_cue": "funrounds.flavor.knife_round_start"` in a FunRounds JSONC mode object, or in the main config's `defaults` object to share it across modes. Set `"round_bgm_cue": false` on a mode to clear the inherited cue. Use a non-spatial Sounds playlist. The mode BGM replaces `announcements.round_start` only if it actually plays on the same tick.
- **Ghost breathing**: Set `breath_interval` (seconds; `0` disables breathing) and `breath_distance` in the mode's `visual.ghost` object. The smaller configured distance limit wins; a gameplay limit of `0` leaves the Sounds playlist's distance setting in effect.
- **Chat prefix**: Set `chat_prefix_marker` (e.g. `"<prefix>"`) to use the prefix supplied by `imomoe_chat_prefix` for `!sound` in chat. If either is absent, or the player runs `sound` in the console, only the reply body is shown.

---

### Cue Mapping

#### Spatial Tactical Keys (`funrounds.tactical.*`)

In `sounds.jsonc`, use the short key emitted by gameplay under `funrounds.tactical` and set `"spatial": true`. Tactical cues reach all listeners in range regardless of `!sound`. These are common triggers; adding a key does not create a gameplay trigger.

| Key | Trigger |
| --- | --- |
| `ghost_breath` | Ghost breathing pulse |
| `suicide_warning`, `suicide_explosion` | Suicide bomb warning / detonation |
| `chrono_teleport` | Zeus teleport arrival |
| `chrono_stasis_lock`, `chrono_stasis_kill` | Stasis lock / execution kill |
| `grapple_attach`, `grapple_release` | Grapple attach / release |
| `explosive_bullet` | Explosive bullet blast |
| `chicken_eat_heal`, `chicken_eat_overfull`, `chicken_eat_fatal`, `chicken_eat_switch` | Chicken eat heal / overfull / fatal / bomb switch |
| `chicken_explosion`, `chicken_revenge` | Chicken explosion / revenge damage |
| `c4_revenge_spawn`, `c4_revenge_explosion`, `c4_revenge_retire` | C4 revenge chicken spawn / explosion / retire |
| `chicken_idle`, `chicken_panic` | Chicken mode idle / panic |
| `wood_build_toggle`, `wood_build_place`, `wood_build_complete` | Switch blueprint, place, finish building |
| `parry_block`, `parry_deflect`, `parry_fumble` | Knife block, deflection, failed parry |
| `weapon_charge_start`, `weapon_charge_fire` | Default cues for charging and firing; gameplay can select other cues |

#### Preference-Controlled Keys (`!sound`)

The dot in an outcome key is literal. For example, put `"round_end.ct": { "clips": [] }` inside `announcements` to mute CT wins without affecting other results.

| Key | Trigger & Audience |
| --- | --- |
| `announcements.combo.<N>` | Hostile kills within `combo_window_seconds` (`all` or `actor`) |
| `announcements.headshot_streak.<N>` | The Nth headshot kill in this life and round. Other kills do not interrupt the count; death, a new round, or disconnect resets it. Unconfigured counts fall back to `headshot`. |
| `announcements.join_server` | Human full connect (`actor` or `all`, bots skipped) |
| `announcements.round_end.ct`, `round_end.t`, `round_end.draw` | All listeners. A missing outcome key or one with no available tracks falls back to `announcements.round_end`; an explicit `"clips": []` stays silent. |
| `funrounds.flavor.player_blind`, `regeneration`, `<name>` | Blinded player, regen player, and `round_bgm_cue` tracks (non-spatial) |

> [!NOTE]
> `round_end.*` routing requires S2SDK `GetEventInt` ([bindings/s2sdk.pplugin](../bindings/s2sdk.pplugin)); trimmed providers missing it log a warning and fall back to shared `round_end`.
