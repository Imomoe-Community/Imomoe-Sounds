// Copyright (C) 2026 Mai Ooizumi
// SPDX-License-Identifier: AGPL-3.0-or-later

mod chat_prefix;
mod combat;
mod playback;
mod playlist;
mod preferences;
#[allow(dead_code, non_camel_case_types)]
mod s2sdk;
#[cfg(test)]
mod test_support;

use combat::{Combat, classify};
use playback::{Playback, Target, dispatch};
use playlist::Config;
use plugify::{Arr, Str, register_plugin};
use preferences::Preferences;
use s2sdk::{CSTeam, ConCommandContext, ConVarFlag, EventHookError, HookMode, ResultType};
use std::error::Error;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Mutex;
use std::thread::{self, ThreadId};

const EVENTS: &[&str] = &[
    "round_prestart",
    "round_start",
    "round_freeze_end",
    "round_end",
    "player_connect_full",
    "player_death",
    "round_mvp",
    "player_disconnect",
];
const SOUND_COMMAND: &str = "sound";
const STOP_COMMAND: &str = "stop";
const EXCLUSIVE_CONVAR: &str = "imomoe_sounds_exclusive";
const EXCLUSIVE_DEFAULT: bool = true;
const CVAR_CONFIG: &str = "imomoe/imomoe_sounds.cfg";

static STATE: Mutex<Option<State>> = Mutex::new(None);

// A slot can be reused before a queued combat batch reaches playback.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Actor {
    slot: i32,
    generation: u64,
}

struct State {
    thread: ThreadId,
    playback: Playback,
    preferences: Preferences,
    combat: Combat,
    warmup_combat: Combat,
    teammates_are_enemies: u64,
    exclusive_convar: u64,
    cvar_map: Option<String>,
    live: bool,
    closing: bool,
    lifecycle_hooks: Vec<LifecycleHook>,
    hooks: Vec<&'static str>,
    sound_registered: bool,
    stop_registration: StopRegistration,
    precache: bool,
    pending_round_start: Option<i32>,
    special_round_bgm_tick: Option<i32>,
    observer_schema: ObserverSchema,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum StopRegistration {
    #[default]
    None,
    Listener,
    ConsoleCommand,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LifecycleHook {
    Manifest,
    MapStart,
    MapEnd,
    EntityDeleted,
    GameFrame,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ObserverSchema {
    controller_observer_pawn: Option<i32>,
    pawn_observer_services: Option<i32>,
    observer_mode: Option<i32>,
    observer_target: Option<i32>,
    life_state: Option<i32>,
}

fn with_state<T>(action: impl FnOnce(&mut State) -> T) -> Option<T> {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let state = guard
        .as_mut()
        .filter(|state| state.thread == thread::current().id() && !state.closing)?;
    Some(action(state))
}

fn with_cleanup_state<T>(action: impl FnOnce(&mut State) -> T) -> Option<T> {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let state = guard
        .as_mut()
        .filter(|state| state.thread == thread::current().id())?;
    Some(action(state))
}

fn boundary<T>(name: &str, default: T, action: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(action)) {
        Ok(value) => value,
        Err(_) => {
            plugify::error!("imomoe_sounds: panic in {}", name);
            default
        }
    }
}

fn require_bindings(precache: bool) -> Result<(), Box<dyn Error>> {
    macro_rules! require {
        ($($name:ident),* $(,)?) => {
            $(if unsafe { std::ptr::addr_of!(s2sdk::$name).read() }.is_none() {
                return Err(format!("missing S2SDK binding {}", stringify!($name)).into());
            })*
        };
    }
    require!(
        __s2sdk_IsClientAlive,
        __s2sdk_AddConsoleCommand,
        __s2sdk_RemoveCommand,
        __s2sdk_ReplyToCommand,
        __s2sdk_HookEvent,
        __s2sdk_UnhookEvent,
        __s2sdk_GetEventBool,
        __s2sdk_GetEventString,
        __s2sdk_GetEventPlayerSlot,
        __s2sdk_GetMaxClients,
        __s2sdk_GetClientTeam,
        __s2sdk_IsClientInGame,
        __s2sdk_IsFakeClient,
        __s2sdk_IsClientSourceTV,
        __s2sdk_GetClientSteamID64,
        __s2sdk_GetClientLanguageCode,
        __s2sdk_EntIndexToEntHandle,
        __s2sdk_IsValidEntHandle,
        __s2sdk_GetClientPawn,
        __s2sdk_GetClientAbsOrigin,
        __s2sdk_GetEntityAbsOrigin,
        __s2sdk_EmitSoundToClient,
        __s2sdk_StopSound,
        __s2sdk_GetGameTickCount,
        __s2sdk_GetGameTime,
        __s2sdk_FindConVar,
        __s2sdk_GetConVarBool,
        __s2sdk_CreateConVarBool,
        __s2sdk_GetGameRules,
        __s2sdk_GetSchemaOffset,
        __s2sdk_GetEntSchema2,
        __s2sdk_EntHandleToEntPointer,
        __s2sdk_OnMapStart_Register,
        __s2sdk_OnMapStart_Unregister,
        __s2sdk_OnMapEnd_Register,
        __s2sdk_OnMapEnd_Unregister,
        __s2sdk_OnEntityDeleted_Register,
        __s2sdk_OnEntityDeleted_Unregister,
        __s2sdk_OnGameFrame_Register,
        __s2sdk_OnGameFrame_Unregister,
    );
    if precache {
        require!(
            __s2sdk_GetServerAddons,
            __s2sdk_Precache,
            __s2sdk_ReadFileVPK,
            __s2sdk_OnBuildGameSessionManifest_Register,
            __s2sdk_OnBuildGameSessionManifest_Unregister,
        );
    }
    Ok(())
}

fn valid_convar(handle: u64) -> bool {
    handle != 0 && handle as u16 != u16::MAX
}

fn create_exclusive_convar() -> u64 {
    // S2SDK caches an invalid lookup, which would prevent creating the same name.
    s2sdk::CreateConVarBool(
        &Str::from_str(EXCLUSIVE_CONVAR),
        EXCLUSIVE_DEFAULT,
        &Str::from_str(
            "Play only the highest-priority kill cue per tick (1=exclusive, 0=stack dimensions)",
        ),
        ConVarFlag::None,
        false,
        false,
        false,
        false,
    )
}

fn ensure_cvar_config(directory: &Path) -> io::Result<()> {
    seed_cvar_config(directory, |file| {
        writeln!(file, "{EXCLUSIVE_CONVAR} {}", u8::from(EXCLUSIVE_DEFAULT))
    })
}

fn seed_cvar_config(
    directory: &Path,
    write_defaults: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> io::Result<()> {
    let path = directory.join(CVAR_CONFIG);
    fs::create_dir_all(directory.join("imomoe"))?;
    match OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(mut file) => {
            let result = write_defaults(&mut file).and_then(|()| file.sync_all());
            drop(file);
            if result.is_err()
                && let Err(cleanup) = fs::remove_file(&path)
                && cleanup.kind() != io::ErrorKind::NotFound
            {
                plugify::warning!(
                    "imomoe_sounds: cannot remove incomplete cfg/{}: {}",
                    CVAR_CONFIG,
                    cleanup
                );
            }
            result
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && path.is_file() => Ok(()),
        Err(error) => Err(error),
    }
}

fn exec_cvar_config() {
    let (Some(game_directory), Some(exec)) = (
        unsafe { std::ptr::addr_of!(s2sdk::__s2sdk_GetGameDirectory).read() },
        unsafe { std::ptr::addr_of!(s2sdk::__s2sdk_ServerCommandEx).read() },
    ) else {
        plugify::warning!(
            "imomoe_sounds: ConVar CFG requires S2SDK GetGameDirectory and ServerCommandEx"
        );
        return;
    };
    let game_directory = unsafe { game_directory() };
    let root = game_directory.as_str();
    if root.is_empty() {
        plugify::warning!("imomoe_sounds: cannot resolve game directory for ConVar CFG");
        return;
    }
    let directory = Path::new(root).join("csgo").join("cfg");
    if let Err(error) = ensure_cvar_config(&directory) {
        plugify::warning!("imomoe_sounds: cannot load cfg/{}: {}", CVAR_CONFIG, error);
        return;
    }
    let _ = unsafe { exec(&Str::from_str("exec imomoe/imomoe_sounds.cfg")) };
    plugify::info!("imomoe_sounds: requested exec {}", CVAR_CONFIG);
}

fn current_cvar_map() -> Option<String> {
    let get = unsafe { std::ptr::addr_of!(s2sdk::__s2sdk_GetCurrentMap).read() }?;
    let map = unsafe { get() };
    let name = map.as_str();
    (!name.is_empty()).then(|| name.to_owned())
}

fn prepare_state() -> Result<State, Box<dyn Error>> {
    let root = plugify::CONFIGS_DIR
        .get()
        .ok_or("Plugify config directory unavailable")?;
    let dir = Path::new(root).join("imomoe_sounds");
    let path = dir.join("sounds.jsonc");
    let config = std::fs::read_to_string(&path)
        .map_err(Box::<dyn Error>::from)
        .and_then(|text| Config::parse(&text))
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let precache = config.workshop.is_some();
    require_bindings(precache)?;
    let mut preferences = Preferences::new(
        dir.join("player_preferences.json"),
        config.enabled_by_default,
    );
    if let Err(error) = preferences.load() {
        plugify::warning!(
            "imomoe_sounds: cannot read player_preferences.json: {}; using session preferences",
            error
        );
    }
    let state = State {
        thread: thread::current().id(),
        playback: Playback::new(config)?,
        preferences,
        combat: Combat::default(),
        warmup_combat: Combat::default(),
        teammates_are_enemies: s2sdk::FindConVar(&Str::from_str("mp_teammates_are_enemies")),
        exclusive_convar: create_exclusive_convar(),
        cvar_map: current_cvar_map(),
        live: false,
        closing: false,
        lifecycle_hooks: Vec::new(),
        hooks: Vec::new(),
        sound_registered: false,
        stop_registration: StopRegistration::None,
        precache,
        pending_round_start: None,
        special_round_bgm_tick: None,
        observer_schema: ObserverSchema::default(),
    };
    Ok(state)
}

fn start() -> Result<(), Box<dyn Error>> {
    let result = boundary(
        "start",
        Err("imomoe_sounds: initialization panicked".into()),
        start_inner,
    );
    if let Err(start_error) = result {
        if STATE.lock().unwrap_or_else(|e| e.into_inner()).is_some()
            && let Err(cleanup_error) = boundary(
                "startup rollback",
                Err("imomoe_sounds: startup rollback panicked".into()),
                cleanup,
            )
        {
            return Err(format!("{start_error}; startup rollback failed: {cleanup_error}").into());
        }
        return Err(start_error);
    }
    Ok(())
}

fn start_inner() -> Result<(), Box<dyn Error>> {
    let state = match prepare_state() {
        Ok(state) => state,
        Err(error) => {
            plugify::error!("imomoe_sounds: {}; sounds disabled", error);
            return Ok(());
        }
    };
    let precache = state.precache;
    let exclusive_registered = valid_convar(state.exclusive_convar);
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(state);
    if unsafe { std::ptr::addr_of!(s2sdk::__s2sdk_GetEventInt).read() }.is_none() {
        plugify::warning!(
            "imomoe_sounds: GetEventInt unavailable; round results use the common cue"
        );
    }
    register_lifecycle_hook(LifecycleHook::MapEnd, || {
        s2sdk::OnMapEnd_Register(on_map_end)
    });
    register_lifecycle_hook(LifecycleHook::MapStart, || {
        s2sdk::OnMapStart_Register(on_map_start)
    });
    register_lifecycle_hook(LifecycleHook::EntityDeleted, || {
        s2sdk::OnEntityDeleted_Register(on_entity_deleted)
    });
    register_lifecycle_hook(LifecycleHook::GameFrame, || {
        s2sdk::OnGameFrame_Register(on_game_frame)
    });
    if precache {
        register_lifecycle_hook(LifecycleHook::Manifest, || {
            s2sdk::OnBuildGameSessionManifest_Register(on_manifest)
        });
    }
    for &event in EVENTS {
        let result = s2sdk::HookEvent(&Str::from_str(event), on_event, event_mode(event));
        if result == EventHookError::Okay {
            with_state(|state| state.hooks.push(event));
        } else {
            plugify::warning!("imomoe_sounds: cannot observe {}: {:?}", event, result);
        }
    }
    let registered = s2sdk::AddConsoleCommand(
        &Str::from_str(SOUND_COMMAND),
        &Str::from_str("Toggle extra announcements"),
        ConVarFlag::ClientCanExecute,
        on_sound_command,
        HookMode::Pre,
    );
    with_state(|state| state.sound_registered = registered);
    if !registered {
        plugify::warning!("imomoe_sounds: !sound is already in use or could not be registered");
    }
    let stop_registration = register_stop_command();
    with_state(|state| state.stop_registration = stop_registration);
    if stop_registration == StopRegistration::None {
        plugify::warning!("imomoe_sounds: !stop is already in use or could not be registered");
    }
    if exclusive_registered {
        if unsafe { std::ptr::addr_of!(s2sdk::__s2sdk_GetCurrentMap).read() }.is_none() {
            plugify::warning!("imomoe_sounds: ConVar CFG map reload requires S2SDK GetCurrentMap");
        }
        exec_cvar_config();
    } else {
        plugify::warning!(
            "imomoe_sounds: cannot register {}; using the exclusive default",
            EXCLUSIVE_CONVAR
        );
    }
    Ok(())
}

fn register_stop_command() -> StopRegistration {
    let listener_ready = unsafe {
        std::ptr::addr_of!(s2sdk::__s2sdk_AddCommandListener)
            .read()
            .is_some()
            && std::ptr::addr_of!(s2sdk::__s2sdk_RemoveCommandListener)
                .read()
                .is_some()
    };
    if listener_ready
        && s2sdk::AddCommandListener(&Str::from_str(STOP_COMMAND), on_stop_command, HookMode::Pre)
    {
        return StopRegistration::Listener;
    }
    if s2sdk::AddConsoleCommand(
        &Str::from_str(STOP_COMMAND),
        &Str::from_str("Stop currently playing sounds and music"),
        ConVarFlag::ClientCanExecute,
        on_stop_command,
        HookMode::Pre,
    ) {
        return StopRegistration::ConsoleCommand;
    }
    StopRegistration::None
}

fn register_lifecycle_hook(hook: LifecycleHook, register: impl FnOnce()) {
    with_state(|state| state.lifecycle_hooks.push(hook));
    register();
}

fn event_mode(name: &str) -> HookMode {
    if name == "round_prestart" {
        HookMode::Pre
    } else {
        HookMode::Post
    }
}

fn end() -> Result<(), Box<dyn Error>> {
    boundary(
        "end",
        Err("imomoe_sounds: cleanup panicked".into()),
        cleanup,
    )
}

fn cleanup() -> Result<(), Box<dyn Error>> {
    let lifecycle_hooks = {
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = guard.as_mut() else {
            return Ok(());
        };
        if state.thread != thread::current().id() {
            return Err("imomoe_sounds: cleanup must run on its game thread".into());
        }
        state.closing = true;
        state.lifecycle_hooks.clone()
    };
    for hook in lifecycle_hooks {
        match hook {
            LifecycleHook::Manifest => s2sdk::OnBuildGameSessionManifest_Unregister(on_manifest),
            LifecycleHook::MapStart => s2sdk::OnMapStart_Unregister(on_map_start),
            LifecycleHook::MapEnd => s2sdk::OnMapEnd_Unregister(on_map_end),
            LifecycleHook::EntityDeleted => s2sdk::OnEntityDeleted_Unregister(on_entity_deleted),
            LifecycleHook::GameFrame => s2sdk::OnGameFrame_Unregister(on_game_frame),
        }
        with_cleanup_state(|state| {
            state
                .lifecycle_hooks
                .retain(|registered| *registered != hook)
        });
    }

    let mut errors = Vec::new();
    let (sound_registered, stop_registration, hooks) = with_cleanup_state(|state| {
        (
            state.sound_registered,
            state.stop_registration,
            state.hooks.clone(),
        )
    })
    .expect("state was present at cleanup start");
    if sound_registered {
        if s2sdk::RemoveCommand(&Str::from_str(SOUND_COMMAND), on_sound_command) {
            with_cleanup_state(|state| state.sound_registered = false);
        } else {
            errors.push(format!("cannot remove command {SOUND_COMMAND}"));
        }
    }
    match stop_registration {
        StopRegistration::Listener => {
            if s2sdk::RemoveCommandListener(
                &Str::from_str(STOP_COMMAND),
                on_stop_command,
                HookMode::Pre,
            ) {
                with_cleanup_state(|state| state.stop_registration = StopRegistration::None);
            } else {
                errors.push(format!("cannot remove command listener {STOP_COMMAND}"));
            }
        }
        StopRegistration::ConsoleCommand => {
            if s2sdk::RemoveCommand(&Str::from_str(STOP_COMMAND), on_stop_command) {
                with_cleanup_state(|state| state.stop_registration = StopRegistration::None);
            } else {
                errors.push(format!("cannot remove command {STOP_COMMAND}"));
            }
        }
        StopRegistration::None => {}
    }
    for event in hooks {
        match s2sdk::UnhookEvent(&Str::from_str(event), on_event, event_mode(event)) {
            EventHookError::Okay | EventHookError::NotActive | EventHookError::InvalidCallback => {
                with_cleanup_state(|state| state.hooks.retain(|registered| *registered != event));
            }
            result => errors.push(format!("cannot remove event {event}: {result:?}")),
        }
    }
    let (tracks, flush_result) = with_cleanup_state(|state| {
        state.live = false;
        (state.playback.take_all_tracks(), state.preferences.flush())
    })
    .expect("state was present during cleanup");
    playback::stop_tracks(tracks);
    if let Err(error) = flush_result {
        errors.push(format!("cannot save player_preferences.json: {error}"));
    }
    if !errors.is_empty() {
        return Err(format!("imomoe_sounds: cleanup incomplete: {}", errors.join("; ")).into());
    }
    STATE.lock().unwrap_or_else(|e| e.into_inner()).take();
    Ok(())
}

unsafe extern "C" fn on_map_start() {
    boundary("map start", (), || {
        let map = current_cvar_map();
        let reload = with_state(|state| {
            state.live = true;
            let Some(map) = map else { return false };
            if state.cvar_map.as_ref() == Some(&map) {
                return false;
            }
            // Startup covered the initial map and its Steam same-map reload.
            state.cvar_map.replace(map).is_some() && valid_convar(state.exclusive_convar)
        });
        if reload == Some(true) {
            exec_cvar_config();
        }
    });
}

unsafe extern "C" fn on_map_end() {
    boundary("map end", (), || {
        let result = with_state(|state| {
            state.live = false;
            state.combat = Combat::default();
            state.warmup_combat = Combat::default();
            state.pending_round_start = None;
            state.special_round_bgm_tick = None;
            state.observer_schema = ObserverSchema::default();
            state.playback.reset_map();
            state.preferences.flush()
        });
        if let Some(Err(error)) = result {
            plugify::error!(
                "imomoe_sounds: cannot save player_preferences.json: {}",
                error
            );
        }
    });
}

unsafe extern "C" fn on_entity_deleted(handle: i32) {
    boundary("entity deleted", (), || {
        with_state(|state| state.playback.forget_entity(handle));
    });
}

fn dispatch_death_batch(actor: Actor, cues: &[String], exclusive: bool) {
    let target = Target::Combat(actor);
    if exclusive {
        dispatch(cues.iter().map(String::as_str), target);
        return;
    }
    let mut groups: Vec<(_, Vec<&str>)> = Vec::new();
    for cue in cues {
        let dimension = combat::cue_dimension(cue);
        if let Some((_, candidates)) = groups.iter_mut().find(|(group, _)| *group == dimension) {
            candidates.push(cue);
        } else {
            groups.push((dimension, vec![cue]));
        }
    }
    for (_, candidates) in groups {
        dispatch(candidates, target);
    }
}

unsafe extern "C" fn on_game_frame(_: bool, _: bool, _: bool) {
    boundary("game frame", (), || {
        let Some((batches, play_round_start, exclusive, current_tick)) = with_state(|state| {
            let current_tick = s2sdk::GetGameTickCount();
            let mut batches = state.combat.take_pending_before(current_tick);
            batches.extend(state.warmup_combat.take_pending_before(current_tick));
            let pending = state.pending_round_start.take();
            let replacement = replaces_round_start(pending, state.special_round_bgm_tick);
            if state.special_round_bgm_tick != pending {
                state.special_round_bgm_tick = None;
            }
            let exclusive = if !batches.is_empty() && valid_convar(state.exclusive_convar) {
                s2sdk::GetConVarBool(state.exclusive_convar)
            } else {
                EXCLUSIVE_DEFAULT
            };
            (
                batches,
                pending.is_some() && !replacement,
                exclusive,
                current_tick,
            )
        }) else {
            return;
        };
        for (actor, cues) in batches {
            dispatch_death_batch(actor, &cues, exclusive);
        }
        // A dead or departed actor may still own part of the batch.
        with_state(|state| state.playback.finish_actor_resets_before(current_tick));
        if play_round_start {
            dispatch(["round_start"], Target::All);
        }
    });
}

unsafe extern "C" fn on_manifest() {
    boundary("game session manifest", (), || {
        let Some(config) = with_state(|state| state.playback.config.clone()) else {
            return;
        };
        let ready = playback::precache(&config);
        with_state(|state| state.playback.mounted = ready);
    });
}

fn steam_id(slot: i32) -> Option<u64> {
    if !(0..s2sdk::GetMaxClients()).contains(&slot)
        || !s2sdk::IsClientInGame(slot)
        || s2sdk::IsFakeClient(slot)
    {
        return None;
    }
    let id = s2sdk::GetClientSteamID64(slot);
    (id != 0).then_some(id)
}

fn reply_prefix(context: ConCommandContext, prefix_replies: bool) -> String {
    if context == ConCommandContext::Chat && prefix_replies {
        chat_prefix::draw().unwrap_or_default()
    } else {
        String::new()
    }
}

unsafe extern "C" fn on_sound_command(
    slot: i32,
    context: ConCommandContext,
    _: &Arr<Str>,
) -> ResultType {
    boundary("!sound", ResultType::Continue, || {
        toggle_sound(slot, context)
    })
}

unsafe extern "C" fn on_stop_command(
    slot: i32,
    context: ConCommandContext,
    _: &Arr<Str>,
) -> ResultType {
    boundary("!stop", ResultType::Continue, || stop_sound(slot, context))
}

fn toggle_sound(slot: i32, context: ConCommandContext) -> ResultType {
    let Some(steam) = steam_id(slot) else {
        return ResultType::Continue;
    };
    let Some(((enabled, save), prefix_replies)) = with_state(|state| {
        (
            state.preferences.toggle(steam),
            state.playback.config.prefix_sound_replies,
        )
    }) else {
        return ResultType::Continue;
    };
    if !enabled {
        playback::stop_client_sounds(slot);
    }
    let mut message = reply_prefix(context, prefix_replies);
    let chinese = s2sdk::GetClientLanguageCode(slot)
        .as_str()
        .starts_with("zh");
    message.push_str(match (chinese, enabled) {
        (true, true) => "已开启播报音效",
        (true, false) => "已关闭播报音效",
        (false, true) => "Announcements enabled.",
        (false, false) => "Announcements muted.",
    });
    if let Err(error) = save {
        plugify::error!(
            "imomoe_sounds: cannot save player_preferences.json: {}",
            error
        );
        message.push_str(if chinese {
            "（本次会话；保存失败）"
        } else {
            " (this session; saving failed)"
        });
    }
    s2sdk::ReplyToCommand(context, slot, &Str::from_str(&message));
    ResultType::Handled
}

fn stop_sound(slot: i32, context: ConCommandContext) -> ResultType {
    if steam_id(slot).is_none() {
        return ResultType::Continue;
    }
    let Some(prefix_replies) = with_state(|state| state.playback.config.prefix_sound_replies)
    else {
        return ResultType::Continue;
    };
    playback::stop_client_sounds(slot);
    let mut message = reply_prefix(context, prefix_replies);
    let chinese = s2sdk::GetClientLanguageCode(slot)
        .as_str()
        .starts_with("zh");
    message.push_str(if chinese {
        "已停止当前播放的音效"
    } else {
        "Stopped currently playing sounds."
    });
    s2sdk::ReplyToCommand(context, slot, &Str::from_str(&message));
    ResultType::Handled
}

fn player_slot(event: usize, key: &str) -> i32 {
    s2sdk::GetEventPlayerSlot(event, &Str::from_str(key))
}

fn playing_team(slot: i32, max: i32) -> Option<CSTeam> {
    if !(0..max).contains(&slot) {
        return None;
    }
    let team = s2sdk::GetClientTeam(slot);
    matches!(team, CSTeam::T | CSTeam::CT).then_some(team)
}

fn warmup() -> Option<bool> {
    let rules = s2sdk::GetGameRules();
    let class = Str::from_str("CCSGameRules");
    let field = Str::from_str("m_bWarmupPeriod");
    if rules == 0 || s2sdk::GetSchemaOffset(&class, &field) < 0 {
        return None;
    }
    Some(s2sdk::GetEntSchema2(rules, &class, &field, 0) != 0)
}

impl ObserverSchema {
    fn resolve_missing(&mut self) {
        fn resolve(cached: &mut Option<i32>, class: &str, field: &str) {
            if cached.is_none() {
                let offset = s2sdk::GetSchemaOffset(&Str::from_str(class), &Str::from_str(field));
                *cached = (offset >= 0).then_some(offset);
            }
        }
        resolve(
            &mut self.controller_observer_pawn,
            "CCSPlayerController",
            "m_hObserverPawn",
        );
        resolve(
            &mut self.pawn_observer_services,
            "CBasePlayerPawn",
            "m_pObserverServices",
        );
        resolve(
            &mut self.observer_mode,
            "CPlayer_ObserverServices",
            "m_iObserverMode",
        );
        resolve(
            &mut self.observer_target,
            "CPlayer_ObserverServices",
            "m_hObserverTarget",
        );
        resolve(&mut self.life_state, "CBaseEntity", "m_lifeState");
    }
}

unsafe fn read_schema<T: Copy>(entity: usize, offset: i32) -> T {
    unsafe { std::ptr::read_unaligned((entity as *const u8).add(offset as usize).cast::<T>()) }
}

fn observer_target_origin(slot: i32, schema: &ObserverSchema) -> Option<plugify::Vec3> {
    let observer_pawn_offset = schema.controller_observer_pawn?;
    let observer_services_offset = schema.pawn_observer_services?;
    let observer_mode_offset = schema.observer_mode?;
    let observer_target_offset = schema.observer_target?;
    // S2SDK's GetController(CPlayerSlot) resolves the controller at slot + 1.
    let controller_handle = s2sdk::EntIndexToEntHandle(slot + 1);
    if !s2sdk::IsValidEntHandle(controller_handle) {
        return None;
    }
    let controller = s2sdk::EntHandleToEntPointer(controller_handle);
    if controller == 0 {
        return None;
    }
    let observer_pawn_handle = unsafe { read_schema::<i32>(controller, observer_pawn_offset) };
    if !s2sdk::IsValidEntHandle(observer_pawn_handle) {
        return None;
    }
    let observer_pawn = s2sdk::EntHandleToEntPointer(observer_pawn_handle);
    if observer_pawn == 0 {
        return None;
    }
    let services = unsafe { read_schema::<usize>(observer_pawn, observer_services_offset) };
    if services == 0 || unsafe { read_schema::<u8>(services, observer_mode_offset) } != 2 {
        return None;
    }
    let target = unsafe { read_schema::<i32>(services, observer_target_offset) };
    s2sdk::IsValidEntHandle(target).then(|| s2sdk::GetEntityAbsOrigin(target))
}

pub(crate) fn listener_origin(slot: i32, schema: &ObserverSchema) -> Option<plugify::Vec3> {
    let pawn = s2sdk::GetClientPawn(slot);
    if pawn != 0 {
        // GetClientPawn returns controller.m_hPawn, which can be CCSObserverPawn.
        let controller_handle = s2sdk::EntIndexToEntHandle(slot + 1);
        if s2sdk::IsValidEntHandle(controller_handle) {
            let controller = s2sdk::EntHandleToEntPointer(controller_handle);
            if controller != 0 {
                let is_observer_pawn = schema.controller_observer_pawn.is_some_and(|offset| {
                    let observer = unsafe { read_schema::<i32>(controller, offset) };
                    s2sdk::IsValidEntHandle(observer)
                        && s2sdk::EntHandleToEntPointer(observer) == pawn
                });
                let alive = schema.life_state.map_or_else(
                    || s2sdk::IsClientAlive(slot),
                    |offset| unsafe { read_schema::<u8>(pawn, offset) == 0 },
                );
                if !is_observer_pawn && alive {
                    return Some(s2sdk::GetClientAbsOrigin(slot));
                }
            }
        }
    }
    observer_target_origin(slot, schema)
}

fn replaces_round_start(pending: Option<i32>, replacement: Option<i32>) -> bool {
    pending.is_some_and(|tick| replacement == Some(tick))
}

fn round_result_cue(winner: i32, reason: i32) -> Option<&'static str> {
    // SDK CSRoundEndReason::Draw = 10; winner 1 also occurs at GameStart.
    match (winner, reason) {
        (2, _) => Some("round_end.t"),
        (3, _) => Some("round_end.ct"),
        (0 | 1, 10) => Some("round_end.draw"),
        _ => None,
    }
}

fn announce_death(event: usize) {
    let warmup_death = warmup() != Some(false);
    let victim = player_slot(event, "userid");
    let attacker = player_slot(event, "attacker");
    let max = s2sdk::GetMaxClients();
    let Some(victim_team) = playing_team(victim, max) else {
        return;
    };
    let team = playing_team(attacker, max);
    let same_team = team == Some(victim_team);
    let ffa = same_team
        && with_state(|state| state.teammates_are_enemies)
            .is_some_and(|handle| handle as u16 != u16::MAX && s2sdk::GetConVarBool(handle));
    let weapon = s2sdk::GetEventString(event, &Str::from_str("weapon"));
    let headshot = s2sdk::GetEventBool(event, &Str::from_str("headshot"));
    let tick = s2sdk::GetGameTickCount();
    let game_time = f64::from(s2sdk::GetGameTime());
    let immediate = with_state(|state| {
        let death = classify(
            victim,
            team.map(|_| state.playback.actor(attacker)),
            same_team,
            ffa,
            weapon.as_str(),
            headshot,
        );
        state.playback.actor_died(victim, tick);
        let combo_window = state.playback.config.combo_window_seconds;
        let shutdown_min = state.playback.config.shutdown_min_streak;
        let combat = if warmup_death {
            &mut state.warmup_combat
        } else {
            &mut state.combat
        };
        combat.death(victim, death, tick, game_time, combo_window, shutdown_min)
    })
    .flatten();
    if let Some(cue) = immediate {
        dispatch([cue], Target::Event(victim));
    }
}

unsafe extern "C" fn on_event(name: &Str, event: usize, _: bool) -> ResultType {
    boundary("game event", ResultType::Continue, || {
        if event == 0 || with_state(|_| ()).is_none() {
            return ResultType::Continue;
        }
        match name.as_str() {
            "round_prestart" => {
                let tracks = with_state(|state| {
                    state.combat.new_round();
                    state.warmup_combat.new_round();
                    state.playback.cancel_pending_actor_resets();
                    state.pending_round_start = None;
                    state.special_round_bgm_tick = None;
                    state.playback.take_interruptible()
                })
                .unwrap_or_default();
                playback::stop_world(tracks);
            }
            "round_start" => {
                let Some(mut schema) = with_state(|state| state.observer_schema) else {
                    return ResultType::Continue;
                };
                schema.resolve_missing();
                let tick = s2sdk::GetGameTickCount();
                with_state(|state| {
                    state.observer_schema = schema;
                    state.live = true;
                    state.pending_round_start = Some(tick);
                });
            }
            "round_freeze_end" => {
                dispatch(["freeze_end"], Target::All);
            }
            "round_end" => {
                let specific =
                    if unsafe { std::ptr::addr_of!(s2sdk::__s2sdk_GetEventInt).read() }.is_some() {
                        let winner = s2sdk::GetEventInt(event, &Str::from_str("winner"));
                        let reason = s2sdk::GetEventInt(event, &Str::from_str("reason"));
                        round_result_cue(winner, reason)
                    } else {
                        None
                    };
                dispatch(specific.into_iter().chain(["round_end"]), Target::All);
            }
            "player_connect_full" => {
                let slot = player_slot(event, "userid");
                if (0..s2sdk::GetMaxClients()).contains(&slot)
                    && s2sdk::IsClientInGame(slot)
                    && !s2sdk::IsFakeClient(slot)
                {
                    dispatch(["join_server"], Target::Event(slot));
                }
            }
            "player_death" => announce_death(event),
            "round_mvp" => {
                dispatch(["mvp"], Target::Event(player_slot(event, "userid")));
            }
            "player_disconnect" => {
                let slot = player_slot(event, "userid");
                with_state(|state| {
                    let actor = state.playback.actor(slot);
                    let last_batch = state
                        .combat
                        .disconnect(actor)
                        .max(state.warmup_combat.disconnect(actor));
                    state.playback.actor_disconnected(actor, last_batch);
                });
            }
            _ => {}
        }
        ResultType::Continue
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PlayCue(cue: &Str, slot: i32) -> bool {
    boundary("PlayCue", false, || {
        dispatch([cue.as_str()], Target::Client(slot))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn BroadcastCue(cue: &Str, team: i32) -> bool {
    boundary("BroadcastCue", false, || {
        let target = match team {
            0 => Target::All,
            2 => Target::Team(CSTeam::T),
            3 => Target::Team(CSTeam::CT),
            _ => return false,
        };
        dispatch([cue.as_str()], target)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn BroadcastRoundStartCue(cue: &Str) -> bool {
    boundary("BroadcastRoundStartCue", false, || {
        let played = dispatch([cue.as_str()], Target::All);
        if played {
            let tick = s2sdk::GetGameTickCount();
            with_state(|state| state.special_round_bgm_tick = Some(tick));
        }
        played
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PlaySpatialCue(
    cue: &Str,
    entity_handle: i32,
    distance_cap: f32,
    tactical: bool,
) -> bool {
    boundary("PlaySpatialCue", false, || {
        dispatch(
            [cue.as_str()],
            Target::Spatial {
                source: entity_handle,
                distance_cap,
                tactical,
            },
        )
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn StopCue(cue: &Str, entity_handle: i32) -> bool {
    boundary("StopCue", false, || {
        playback::stop_spatial(cue.as_str(), entity_handle)
    })
}

/// Reports whether a tactical cue currently has an available clip.
#[unsafe(no_mangle)]
pub extern "C" fn HasTacticalCue(cue: &Str) -> bool {
    boundary("HasTacticalCue", false, || {
        with_state(|state| state.playback.tactical_ready(cue.as_str())).unwrap_or(false)
    })
}

register_plugin!(start: start, end: end);

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicI32, Ordering},
    };

    static TEST_MUTEX: Mutex<()> = Mutex::new(());
    static EMISSIONS: Mutex<Vec<(String, Vec<i32>)>> = Mutex::new(Vec::new());
    static REMOVE_COMMAND_SUCCEEDS: AtomicBool = AtomicBool::new(false);
    static UNHOOK_EVENT_RETRY: AtomicBool = AtomicBool::new(false);

    unsafe extern "C" fn test_remove_command(_: &Str, _: s2sdk::ConCommandCallback) -> bool {
        REMOVE_COMMAND_SUCCEEDS.load(Ordering::SeqCst)
    }

    unsafe extern "C" fn test_unhook_event(
        name: &Str,
        _: s2sdk::EventCallback,
        _: HookMode,
    ) -> EventHookError {
        if name.as_str() == "player_death" || UNHOOK_EVENT_RETRY.load(Ordering::SeqCst) {
            EventHookError::InvalidCallback
        } else if name.as_str() == "round_end" {
            EventHookError::InvalidEvent
        } else {
            EventHookError::Okay
        }
    }

    #[test]
    fn cvar_cfg_seeds_defaults_once_and_leaves_operator_edits() {
        let cfg = tempfile::tempdir().unwrap();
        let path = cfg.path().join(CVAR_CONFIG);

        ensure_cvar_config(cfg.path()).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "imomoe_sounds_exclusive 1\n"
        );

        let operator_cfg = "// Keep my note\r\nimomoe_sounds_exclusive 0\r\n";
        fs::write(&path, operator_cfg).unwrap();
        ensure_cvar_config(cfg.path()).unwrap();

        assert_eq!(fs::read(&path).unwrap(), operator_cfg.as_bytes());
    }

    #[test]
    fn cvar_cfg_cleans_up_partial_write_and_can_retry() {
        let cfg = tempfile::tempdir().unwrap();
        let path = cfg.path().join(CVAR_CONFIG);
        let error = seed_cvar_config(cfg.path(), |file| {
            file.write_all(b"imomoe_sounds_exclusive ")?;
            Err(io::Error::from(io::ErrorKind::StorageFull))
        })
        .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert!(!path.exists());
        ensure_cvar_config(cfg.path()).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "imomoe_sounds_exclusive 1\n"
        );
    }

    #[test]
    fn failed_unload_keeps_unremoved_registrations_for_a_retry() {
        let _lock = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        crate::test_support::init_plugify_values();
        let dir = tempfile::tempdir().unwrap();
        let preferences_path = dir.path().join("prefs.json");
        fs::create_dir(&preferences_path).unwrap();
        let mut preferences = Preferences::new(preferences_path.clone(), true);
        assert!(preferences.toggle(42).1.is_err());
        fs::remove_dir(&preferences_path).unwrap();
        *STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(State {
            thread: thread::current().id(),
            playback: Playback::new(
                Config::parse(r#"{"announcements":{"round_end":{"clips":["Generic"]}}}"#).unwrap(),
            )
            .unwrap(),
            preferences,
            combat: Combat::default(),
            warmup_combat: Combat::default(),
            teammates_are_enemies: 0,
            exclusive_convar: 0,
            cvar_map: None,
            live: false,
            closing: false,
            lifecycle_hooks: Vec::new(),
            hooks: vec!["player_death", "round_end"],
            sound_registered: true,
            stop_registration: StopRegistration::ConsoleCommand,
            precache: false,
            pending_round_start: None,
            special_round_bgm_tick: None,
            observer_schema: ObserverSchema::default(),
        });
        REMOVE_COMMAND_SUCCEEDS.store(false, Ordering::SeqCst);
        UNHOOK_EVENT_RETRY.store(false, Ordering::SeqCst);
        unsafe {
            s2sdk::__s2sdk_RemoveCommand = Some(test_remove_command);
            s2sdk::__s2sdk_UnhookEvent = Some(test_unhook_event);
        }

        let first = end();
        assert!(first.is_err());
        let (command_remains, events_remain) = STATE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|state| (state.sound_registered, state.hooks.clone()))
            .unwrap();
        assert!(command_remains);
        assert_eq!(events_remain, ["round_end"]);
        assert!(preferences_path.is_file());
        assert!(with_state(|_| ()).is_none());

        REMOVE_COMMAND_SUCCEEDS.store(true, Ordering::SeqCst);
        UNHOOK_EVENT_RETRY.store(true, Ordering::SeqCst);
        assert!(end().is_ok());
        assert!(STATE.lock().unwrap_or_else(|e| e.into_inner()).is_none());
        unsafe {
            s2sdk::__s2sdk_RemoveCommand = None;
            s2sdk::__s2sdk_UnhookEvent = None;
        }
        UNHOOK_EVENT_RETRY.store(false, Ordering::SeqCst);
    }

    unsafe extern "C" fn max_clients() -> i32 {
        5
    }
    unsafe extern "C" fn in_game(slot: i32) -> bool {
        (0..4).contains(&slot)
    }
    unsafe extern "C" fn fake_client(slot: i32) -> bool {
        slot == 3
    }
    unsafe extern "C" fn source_tv(_: i32) -> bool {
        false
    }
    unsafe extern "C" fn steam_id(slot: i32) -> u64 {
        1001 + slot as u64
    }
    unsafe extern "C" fn event_slot(event: usize, _: &Str) -> i32 {
        event as i32 - 10
    }
    unsafe extern "C" fn event_int(event: usize, key: &Str) -> i32 {
        if key.as_str() == "reason" {
            (event / 100) as i32
        } else {
            (event % 10) as i32
        }
    }
    unsafe extern "C" fn entity_handle(_: i32) -> i32 {
        0
    }
    unsafe extern "C" fn emit(_: i32, slots: &Arr<i32>, cue: &Str, _: f32, _: f32) {
        EMISSIONS
            .lock()
            .unwrap()
            .push((cue.as_str().to_owned(), slots.iter().copied().collect()));
    }

    #[test]
    fn automatic_round_cues_play_to_all_and_player_cues_preserve_their_audience() {
        unsafe extern "C" fn unavailable_schema(_: &Str, _: &Str) -> i32 {
            -1
        }
        unsafe extern "C" fn tick() -> i32 {
            42
        }
        let _lock = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        crate::test_support::init_plugify_values();
        unsafe {
            s2sdk::__s2sdk_GetMaxClients = Some(max_clients);
            s2sdk::__s2sdk_IsClientInGame = Some(in_game);
            s2sdk::__s2sdk_IsFakeClient = Some(fake_client);
            s2sdk::__s2sdk_IsClientSourceTV = Some(source_tv);
            s2sdk::__s2sdk_GetClientSteamID64 = Some(steam_id);
            s2sdk::__s2sdk_GetEventPlayerSlot = Some(event_slot);
            s2sdk::__s2sdk_GetEventInt = Some(event_int);
            s2sdk::__s2sdk_GetSchemaOffset = Some(unavailable_schema);
            s2sdk::__s2sdk_GetGameTickCount = Some(tick);
            s2sdk::__s2sdk_EntIndexToEntHandle = Some(entity_handle);
            s2sdk::__s2sdk_EmitSoundToClient = Some(emit);
        }
        let dir = tempfile::tempdir().unwrap();
        let config = Config::parse(
            r#"{"announcements":{
            "join_server":{"audience":"actor","clips":["Join"]},
            "round_start":{"audience":"actor","clips":["Start"]},
            "freeze_end":{"audience":"actor","clips":["Freeze"]},
            "round_end":{"audience":"actor","clips":["Generic"]},
            "round_end.ct":{"clips":["CT"]},
            "round_end.t":{"clips":[]}
        }}"#,
        )
        .unwrap();
        let mut preferences = Preferences::new(dir.path().join("prefs.json"), true);
        preferences.toggle(1002).1.unwrap();
        *STATE.lock().unwrap() = Some(State {
            thread: thread::current().id(),
            playback: Playback::new(config).unwrap(),
            preferences,
            combat: Combat::default(),
            warmup_combat: Combat::default(),
            teammates_are_enemies: 0,
            exclusive_convar: 0,
            cvar_map: None,
            live: true,
            closing: false,
            lifecycle_hooks: Vec::new(),
            hooks: Vec::new(),
            sound_registered: false,
            stop_registration: StopRegistration::None,
            precache: false,
            pending_round_start: None,
            special_round_bgm_tick: None,
            observer_schema: ObserverSchema::default(),
        });
        let fire = |name: &str, event| unsafe { on_event(&Str::from_str(name), event, false) };
        EMISSIONS.lock().unwrap().clear();
        fire("player_connect_full", 10); // Human, actor-only.
        fire("player_connect_full", 11); // Muted human.
        fire("player_connect_full", 13); // BOT.
        fire("player_connect_full", 14); // Disconnected slot.
        assert_eq!(*EMISSIONS.lock().unwrap(), [("Join".into(), vec![0])]);

        EMISSIONS.lock().unwrap().clear();
        fire("round_start", 1);
        assert!(EMISSIONS.lock().unwrap().is_empty()); // Defer for a possible mode BGM.
        unsafe { on_game_frame(false, false, false) };
        fire("round_freeze_end", 1);
        fire("round_end", 1011); // Missing result uses the common round cue.
        assert!(PlayCue(&Str::from_str("round_end"), 0));
        assert!(!PlayCue(&Str::from_str("round_end"), 1)); // Still muted.
        assert_eq!(
            *EMISSIONS.lock().unwrap(),
            [
                ("Start".into(), vec![0, 2]),
                ("Freeze".into(), vec![0, 2]),
                ("Generic".into(), vec![0, 2]),
                ("Generic".into(), vec![0]),
            ]
        );

        let all = Config::parse(
            r#"{"announcements":{
            "join_server":{"audience":"all","clips":["JoinAll"]},
            "round_end":{"clips":["Generic"]},
            "round_end.ct":{"clips":["CT"]},
            "round_end.t":{"clips":[]}
        }}"#,
        )
        .unwrap();
        with_state(|state| state.playback.config = Arc::new(all));
        EMISSIONS.lock().unwrap().clear();
        fire("player_connect_full", 10);
        fire("round_end", 13); // CT-specific.
        fire("round_end", 12); // Explicitly empty T cue stays silent.
        fire("round_end", 1011); // Omitted draw cue uses common cue.
        assert_eq!(
            *EMISSIONS.lock().unwrap(),
            [
                ("JoinAll".into(), vec![0, 2]),
                ("CT".into(), vec![0, 2]),
                ("Generic".into(), vec![0, 2])
            ]
        );
        let draw = Config::parse(
            r#"{"workshop":{
                "id":1,"events":"soundevents/test.vsndevts",
                "resources":{"UnloadedCT":"sounds/test.vsnd"}
            },"announcements":{
            "round_end":{"clips":["Generic"]},
            "round_end.ct":{"clips":["UnloadedCT"]},
            "round_end.draw":{"clips":["Draw"]}
        }}"#,
        )
        .unwrap();
        with_state(|state| state.playback.config = Arc::new(draw));
        EMISSIONS.lock().unwrap().clear();
        fire("round_end", 1010); // No team, Draw.
        fire("round_end", 1011); // Unassigned team, Draw.
        fire("round_end", 1611); // GameStart, not a draw.
        fire("round_end", 1111); // Unknown no-winner reason.
        fire("round_end", 13); // Configured CT cue has no mounted clips.
        unsafe { s2sdk::__s2sdk_GetEventInt = None };
        fire("round_end", 1011); // Trimmed provider falls back to generic even on a draw.
        assert_eq!(
            *EMISSIONS.lock().unwrap(),
            [
                ("Draw".into(), vec![0, 2]),
                ("Draw".into(), vec![0, 2]),
                ("Generic".into(), vec![0, 2]),
                ("Generic".into(), vec![0, 2]),
                ("Generic".into(), vec![0, 2]),
                ("Generic".into(), vec![0, 2])
            ]
        );
        STATE.lock().unwrap().take();
        unsafe {
            s2sdk::__s2sdk_GetMaxClients = None;
            s2sdk::__s2sdk_IsClientInGame = None;
            s2sdk::__s2sdk_IsFakeClient = None;
            s2sdk::__s2sdk_IsClientSourceTV = None;
            s2sdk::__s2sdk_GetClientSteamID64 = None;
            s2sdk::__s2sdk_GetEventPlayerSlot = None;
            s2sdk::__s2sdk_GetEventInt = None;
            s2sdk::__s2sdk_GetSchemaOffset = None;
            s2sdk::__s2sdk_GetGameTickCount = None;
            s2sdk::__s2sdk_EntIndexToEntHandle = None;
            s2sdk::__s2sdk_EmitSoundToClient = None;
        }
    }

    #[test]
    fn missing_is_client_alive_binding_prevents_startup() {
        let error = require_bindings(false).unwrap_err();
        assert_eq!(
            error.to_string(),
            "missing S2SDK binding __s2sdk_IsClientAlive"
        );
    }

    #[test]
    fn only_a_successful_mode_bgm_on_the_round_start_tick_replaces_the_default() {
        static TICK: AtomicI32 = AtomicI32::new(0);
        static STOPS: Mutex<Vec<(i32, String)>> = Mutex::new(Vec::new());
        unsafe extern "C" fn tick() -> i32 {
            TICK.load(Ordering::Relaxed)
        }
        unsafe extern "C" fn unavailable_schema(_: &Str, _: &Str) -> i32 {
            -1
        }
        unsafe extern "C" fn stop(source: i32, event: &Str) {
            STOPS
                .lock()
                .unwrap()
                .push((source, event.as_str().to_owned()));
        }
        with_player_test_state(
            r#"{
                "workshop":{"id":1,"events":"soundevents/test.vsndevts","resources":{"Missing":"sounds/missing.vsnd"}},
                "announcements":{
                    "round_start":{"clips":["Default"]},
                    "mode_bgm":{"clips":["Mode"],"interruptible":true},
                    "unmounted_bgm":{"clips":["Missing"]}
                }
            }"#,
            || {
                unsafe {
                    s2sdk::__s2sdk_GetGameTickCount = Some(tick);
                    s2sdk::__s2sdk_GetSchemaOffset = Some(unavailable_schema);
                    s2sdk::__s2sdk_StopSound = Some(stop);
                }
                with_state(|state| state.preferences.toggle(1002).1.unwrap());
                let start_round = |tick| {
                    TICK.store(tick, Ordering::Relaxed);
                    unsafe { on_event(&Str::from_str("round_start"), 1, false) };
                };
                let next_frame = || {
                    TICK.fetch_add(1, Ordering::Relaxed);
                    unsafe { on_game_frame(false, false, false) };
                };
                let cases = [
                    (42, true, "mode_bgm", true, &["Mode"][..]),
                    (44, true, "unmounted_bgm", false, &["Default"][..]),
                    (46, false, "mode_bgm", true, &["Mode", "Default"][..]),
                ];
                for (tick, dedicated, cue, played, clips) in cases {
                    EMISSIONS.lock().unwrap().clear();
                    start_round(tick);
                    let cue = Str::from_str(cue);
                    assert_eq!(
                        if dedicated {
                            BroadcastRoundStartCue(&cue)
                        } else {
                            BroadcastCue(&cue, 0)
                        },
                        played
                    );
                    next_frame();
                    let expected: Vec<_> = clips
                        .iter()
                        .map(|&clip| (clip.to_owned(), vec![0, 2]))
                        .collect();
                    assert_eq!(
                        *EMISSIONS.lock().unwrap(),
                        expected,
                        "round start tick {tick}"
                    );
                }

                // A real BGM from the previous tick cannot suppress this round.
                EMISSIONS.lock().unwrap().clear();
                assert!(BroadcastRoundStartCue(&Str::from_str("mode_bgm")));
                start_round(48);
                next_frame();
                assert_eq!(
                    *EMISSIONS.lock().unwrap(),
                    [("Mode".into(), vec![0, 2]), ("Default".into(), vec![0, 2]),]
                );
                // Prestart stops the emitted track (not its config key), once.
                unsafe {
                    on_event(&Str::from_str("round_prestart"), 1, false);
                    on_event(&Str::from_str("round_prestart"), 1, false);
                }
                assert_eq!(*STOPS.lock().unwrap(), [(0, "Mode".into())]);
                unsafe {
                    s2sdk::__s2sdk_GetGameTickCount = None;
                    s2sdk::__s2sdk_GetSchemaOffset = None;
                    s2sdk::__s2sdk_StopSound = None;
                }
            },
        );
    }

    #[test]
    fn workshop_manifest_precaches_only_discovered_assets_on_each_map() {
        const ADDON: u64 = 3070244462;
        const TABLE: &str = "soundevents/test.vsndevts_c";
        const LEFT: &str = "sounds/left.vsnd_c";
        const RIGHT: &str = "sounds/right.vsnd_c";
        static MOUNTED: AtomicBool = AtomicBool::new(false);
        static AVAILABLE: Mutex<Vec<&str>> = Mutex::new(Vec::new());
        static READS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
        static PRECACHED: Mutex<Vec<String>> = Mutex::new(Vec::new());

        unsafe extern "C" fn addons() -> Arr<u64> {
            let id = if MOUNTED.load(Ordering::Relaxed) {
                ADDON
            } else {
                ADDON + 1
            };
            Arr::from_slice(&[id])
        }
        unsafe extern "C" fn read(path: &Str, path_id: &Str) -> Str {
            READS
                .lock()
                .unwrap()
                .push((path.as_str().to_owned(), path_id.as_str().to_owned()));
            if AVAILABLE.lock().unwrap().contains(&path.as_str()) {
                Str::from_str("\0compiled")
            } else {
                Str::new()
            }
        }
        unsafe extern "C" fn precache(path: &Str) {
            PRECACHED.lock().unwrap().push(path.as_str().to_owned());
        }
        unsafe extern "C" fn log(
            _: plugify::StrView,
            _: plugify::Severity,
            _: &plugify::SourceLocation,
        ) {
        }

        with_player_test_state(
            r#"{
              "workshop": {
                "id": 3070244462,
                "events": "soundevents/test.vsndevts",
                "resources": {
                  "Addon.Left": "sounds/left.vsnd",
                  "Addon.Right": "sounds/right.vsnd"
                }
              },
              "announcements": {
                "left": {"clips": ["Addon.Left"]},
                "right": {"clips": ["Addon.Right"]},
                "native": {"clips": ["Native"]}
              }
            }"#,
            || {
                plugify::PLUGIN.get_or_init(|| plugify::PluginInfo {
                    id: 0,
                    name: "imomoe_sounds".into(),
                    description: String::new(),
                    version: String::new(),
                    author: String::new(),
                    website: String::new(),
                    license: String::new(),
                    location: String::new(),
                    dependencies: Vec::new(),
                });
                plugify::plugin::init_log(log as *const () as usize);
                unsafe {
                    s2sdk::__s2sdk_GetServerAddons = Some(addons);
                    s2sdk::__s2sdk_ReadFileVPK = Some(read);
                    s2sdk::__s2sdk_Precache = Some(precache);
                }
                EMISSIONS.lock().unwrap().clear();
                let broadcast = |cue| BroadcastCue(&Str::from_str(cue), 0);
                fn assert_table_then_assets<T: Ord + std::fmt::Debug>(
                    mut observed: Vec<T>,
                    mut expected: Vec<T>,
                ) {
                    assert_eq!(observed.first(), expected.first());
                    // Keep the table-first check without requiring sibling assets to be ordered.
                    observed.sort_unstable();
                    expected.sort_unstable();
                    assert_eq!(observed, expected);
                }
                let verify = |reads: &[&str], precached: &[&str], left: bool, right: bool| {
                    let observed = std::mem::take(&mut *READS.lock().unwrap());
                    assert_table_then_assets(
                        observed,
                        reads
                            .iter()
                            .map(|path| (path.to_string(), "GAME".into()))
                            .collect::<Vec<_>>(),
                    );
                    assert_table_then_assets(
                        std::mem::take(&mut *PRECACHED.lock().unwrap()),
                        precached.iter().map(|path| path.to_string()).collect(),
                    );
                    assert_eq!(broadcast("left"), left);
                    assert_eq!(broadcast("right"), right);
                    assert!(broadcast("native"));
                    let events = std::mem::take(&mut *EMISSIONS.lock().unwrap());
                    let expected = [
                        ("Addon.Left", left),
                        ("Addon.Right", right),
                        ("Native", true),
                    ];
                    assert_eq!(
                        events
                            .iter()
                            .map(|(name, _)| name.as_str())
                            .collect::<Vec<_>>(),
                        expected
                            .into_iter()
                            .filter_map(|(event, played)| played.then_some(event))
                            .collect::<Vec<_>>()
                    );
                };

                *AVAILABLE.lock().unwrap() = vec![TABLE, LEFT, RIGHT];
                unsafe { on_manifest() };
                verify(&[], &[], false, false);

                let load_map = |files: &[&'static str]| {
                    *AVAILABLE.lock().unwrap() = files.to_vec();
                    unsafe {
                        on_map_end();
                        on_manifest();
                        on_map_start()
                    };
                };
                MOUNTED.store(true, Ordering::Relaxed);
                load_map(&[TABLE, LEFT]);
                verify(
                    &[TABLE, LEFT, RIGHT],
                    &["soundevents/test.vsndevts", "sounds/left.vsnd"],
                    true,
                    false,
                );

                load_map(&[LEFT, RIGHT]); // Individual files cannot compensate for a missing event table.
                verify(&[TABLE], &[], false, false);

                load_map(&[TABLE, RIGHT]);
                verify(
                    &[TABLE, LEFT, RIGHT],
                    &["soundevents/test.vsndevts", "sounds/right.vsnd"],
                    false,
                    true,
                );

                unsafe {
                    s2sdk::__s2sdk_GetServerAddons = None;
                    s2sdk::__s2sdk_ReadFileVPK = None;
                    s2sdk::__s2sdk_Precache = None;
                }
            },
        );
    }

    pub(super) fn with_player_test_state(config: &str, test: impl FnOnce()) {
        let _lock = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        crate::test_support::init_plugify_values();

        unsafe {
            s2sdk::__s2sdk_GetMaxClients = Some(max_clients);
            s2sdk::__s2sdk_IsClientInGame = Some(in_game);
            s2sdk::__s2sdk_IsFakeClient = Some(fake_client);
            s2sdk::__s2sdk_IsClientSourceTV = Some(source_tv);
            s2sdk::__s2sdk_GetClientSteamID64 = Some(steam_id);
            s2sdk::__s2sdk_EntIndexToEntHandle = Some(entity_handle);
            s2sdk::__s2sdk_EmitSoundToClient = Some(emit);
        }
        let dir = tempfile::tempdir().unwrap();
        *STATE.lock().unwrap() = Some(State {
            thread: thread::current().id(),
            playback: Playback::new(Config::parse(config).unwrap()).unwrap(),
            preferences: Preferences::new(dir.path().join("prefs.json"), true),
            combat: Combat::default(),
            warmup_combat: Combat::default(),
            teammates_are_enemies: 0,
            exclusive_convar: 0,
            cvar_map: None,
            live: true,
            closing: false,
            lifecycle_hooks: Vec::new(),
            hooks: Vec::new(),
            sound_registered: false,
            stop_registration: StopRegistration::None,
            precache: false,
            pending_round_start: None,
            special_round_bgm_tick: None,
            observer_schema: ObserverSchema::default(),
        });
        test();
        STATE.lock().unwrap().take();
        unsafe {
            s2sdk::__s2sdk_GetMaxClients = None;
            s2sdk::__s2sdk_IsClientInGame = None;
            s2sdk::__s2sdk_IsFakeClient = None;
            s2sdk::__s2sdk_IsClientSourceTV = None;
            s2sdk::__s2sdk_GetClientSteamID64 = None;
            s2sdk::__s2sdk_EntIndexToEntHandle = None;
            s2sdk::__s2sdk_EmitSoundToClient = None;
        }
    }

    #[test]
    fn round_start_caches_observer_offsets_until_map_end_and_retries_missing_fields() {
        static LOOKUPS: Mutex<Vec<String>> = Mutex::new(Vec::new());
        static TARGET_READY: AtomicBool = AtomicBool::new(false);
        unsafe extern "C" fn offset(_: &Str, field: &Str) -> i32 {
            let field = field.as_str();
            LOOKUPS.lock().unwrap().push(field.to_owned());
            if field == "m_hObserverTarget" && !TARGET_READY.load(Ordering::Relaxed) {
                -1
            } else {
                0
            }
        }
        unsafe extern "C" fn tick() -> i32 {
            42
        }
        let take_lookups = || {
            let mut lookups = std::mem::take(&mut *LOOKUPS.lock().unwrap());
            lookups.sort_unstable();
            lookups
        };
        let fields = [
            "m_hObserverPawn",
            "m_hObserverTarget",
            "m_iObserverMode",
            "m_lifeState",
            "m_pObserverServices",
        ];
        with_player_test_state("{}", || {
            unsafe {
                s2sdk::__s2sdk_GetSchemaOffset = Some(offset);
                s2sdk::__s2sdk_GetGameTickCount = Some(tick);
            }
            with_state(|state| state.live = false); // No map-start event after hot-load.
            let round_start = || unsafe { on_event(&Str::from_str("round_start"), 1, false) };
            round_start();
            assert_eq!(take_lookups(), fields);

            TARGET_READY.store(true, Ordering::Relaxed);
            round_start();
            assert_eq!(take_lookups(), ["m_hObserverTarget"]);
            round_start();
            assert!(take_lookups().is_empty());

            unsafe { on_map_end() };
            round_start();
            assert_eq!(take_lookups(), fields);
            unsafe {
                s2sdk::__s2sdk_GetSchemaOffset = None;
                s2sdk::__s2sdk_GetGameTickCount = None;
            }
        });
    }

    #[test]
    fn tactical_audio_skips_accounts_while_announcements_respect_mutes() {
        const SOURCE: i32 = 8193;
        const CONTROLLER: i32 = 8194;
        static LIMIT_READS: AtomicI32 = AtomicI32::new(0);
        static ACCOUNT_READS: Mutex<Vec<i32>> = Mutex::new(Vec::new());
        unsafe extern "C" fn limit() -> i32 {
            LIMIT_READS.fetch_add(1, Ordering::Relaxed);
            unsafe { max_clients() }
        }
        unsafe extern "C" fn account(slot: i32) -> u64 {
            ACCOUNT_READS.lock().unwrap().push(slot);
            unsafe { steam_id(slot) }
        }
        unsafe extern "C" fn valid(handle: i32) -> bool {
            matches!(handle, SOURCE | CONTROLLER)
        }
        unsafe extern "C" fn cstv(slot: i32) -> bool {
            slot == 3
        }
        unsafe extern "C" fn pawn(slot: i32) -> usize {
            usize::from(slot == 0)
        }
        unsafe extern "C" fn handle(index: i32) -> i32 {
            if index == 1 { CONTROLLER } else { 0 }
        }
        unsafe extern "C" fn controller(handle: i32) -> usize {
            usize::from(handle == CONTROLLER)
        }
        unsafe extern "C" fn alive(slot: i32) -> bool {
            slot == 0
        }
        unsafe extern "C" fn client_origin(_: i32) -> plugify::Vec3 {
            plugify::Vec3::new(1500., 0., 0.)
        }
        unsafe extern "C" fn origin(_: i32) -> plugify::Vec3 {
            plugify::Vec3::new(0., 0., 0.)
        }

        with_player_test_state(
            include_str!("../configs/imomoe_sounds/sounds.example.jsonc"),
            || {
                unsafe {
                    s2sdk::__s2sdk_GetMaxClients = Some(limit);
                    s2sdk::__s2sdk_GetClientSteamID64 = Some(account);
                    s2sdk::__s2sdk_IsValidEntHandle = Some(valid);
                    s2sdk::__s2sdk_IsClientSourceTV = Some(cstv);
                    s2sdk::__s2sdk_GetClientPawn = Some(pawn);
                    s2sdk::__s2sdk_EntIndexToEntHandle = Some(handle);
                    s2sdk::__s2sdk_EntHandleToEntPointer = Some(controller);
                    s2sdk::__s2sdk_IsClientAlive = Some(alive);
                    s2sdk::__s2sdk_GetClientAbsOrigin = Some(client_origin);
                    s2sdk::__s2sdk_GetEntityAbsOrigin = Some(origin);
                }
                with_state(|state| state.preferences.toggle(1002).1.unwrap());
                EMISSIONS.lock().unwrap().clear();
                assert!(!PlayCue(&Str::from_str("funrounds.flavor.player_blind"), 1));
                assert_eq!(LIMIT_READS.load(Ordering::Relaxed), 0);
                assert!(PlaySpatialCue(
                    &Str::from_str("funrounds.tactical.suicide_explosion"),
                    SOURCE,
                    0.0,
                    true
                ));
                // Free-camera listeners hear neither cue; the alive player is outside the breath cap.
                assert!(PlaySpatialCue(
                    &Str::from_str("funrounds.tactical.ghost_breath"),
                    SOURCE,
                    0.0,
                    true
                ));
                assert!(ACCOUNT_READS.lock().unwrap().is_empty());
                assert!(BroadcastCue(&Str::from_str("round_end"), 0));
                assert_eq!(*ACCOUNT_READS.lock().unwrap(), [0, 1, 2]);
                assert_eq!(
                    *EMISSIONS.lock().unwrap(),
                    [
                        ("BaseGrenade.Explode".into(), vec![0, 3]),
                        ("Hostage.Breath".into(), vec![3]),
                        ("UI.DeathMatchBonusAlertEnd".into(), vec![0, 2, 3]),
                    ]
                );
                unsafe {
                    s2sdk::__s2sdk_IsValidEntHandle = None;
                    s2sdk::__s2sdk_GetClientPawn = None;
                    s2sdk::__s2sdk_EntHandleToEntPointer = None;
                    s2sdk::__s2sdk_IsClientAlive = None;
                    s2sdk::__s2sdk_GetClientAbsOrigin = None;
                    s2sdk::__s2sdk_GetEntityAbsOrigin = None;
                }
            },
        );
    }

    #[test]
    fn spatial_stop_uses_the_latest_cue_for_each_entity_and_event() {
        static STOPS: Mutex<Vec<(i32, String)>> = Mutex::new(Vec::new());
        unsafe extern "C" fn valid(handle: i32) -> bool {
            matches!(handle, 12 | 34)
        }
        unsafe extern "C" fn cstv(slot: i32) -> bool {
            slot == 3
        }
        unsafe extern "C" fn no_pawn(_: i32) -> usize {
            0
        }
        unsafe extern "C" fn stop(source: i32, event: &Str) {
            STOPS.lock().unwrap().push((source, event.as_str().into()));
        }

        with_player_test_state(
            r#"{"funrounds":{"tactical":{
                "old":{"spatial":true,"clips":["Shared"]},
                "new":{"spatial":true,"clips":["Shared"]},
                "other":{"spatial":true,"clips":["Other"]}
            }}}"#,
            || {
                unsafe {
                    s2sdk::__s2sdk_IsValidEntHandle = Some(valid);
                    s2sdk::__s2sdk_IsClientSourceTV = Some(cstv);
                    s2sdk::__s2sdk_GetClientPawn = Some(no_pawn);
                    s2sdk::__s2sdk_StopSound = Some(stop);
                }
                EMISSIONS.lock().unwrap().clear();
                STOPS.lock().unwrap().clear();
                let old = Str::from_str("funrounds.tactical.old");
                let new = Str::from_str("funrounds.tactical.new");
                let other = Str::from_str("funrounds.tactical.other");
                assert!(PlaySpatialCue(&old, 12, 0., true));
                assert!(PlaySpatialCue(&old, 34, 0., true));
                assert!(PlaySpatialCue(&other, 12, 0., true));
                assert!(PlaySpatialCue(&new, 12, 0., true));
                assert!(!StopCue(&old, 12));
                assert!(STOPS.lock().unwrap().is_empty());
                assert!(StopCue(&new, 12));
                assert!(StopCue(&old, 34));
                assert!(StopCue(&other, 12));
                assert!(!StopCue(&new, 12));
                assert_eq!(
                    *STOPS.lock().unwrap(),
                    [
                        (12, "Shared".into()),
                        (34, "Shared".into()),
                        (12, "Other".into())
                    ]
                );
                unsafe {
                    s2sdk::__s2sdk_IsValidEntHandle = None;
                    s2sdk::__s2sdk_GetClientPawn = None;
                    s2sdk::__s2sdk_StopSound = None;
                }
            },
        );
    }

    #[test]
    fn dispatch_death_batch_supports_exclusive_and_stacked_modes_with_actor_sequential() {
        with_player_test_state(
            r#"{"announcements":{
                "first_blood":{"clips":["FB"]},
                "combo":{"2":{"clips":["C2"]}},
                "streak":{"2":{"clips":["S2"]}},
                "headshot_streak":{"1":{"clips":["HS1"]}},
                "headshot":{"clips":["HSFallback"]},
                "kill":{"order":"actor_sequential","clips":["K1","K2"]}
            }}"#,
            assert_death_batch_dispatch,
        );
    }

    fn assert_death_batch_dispatch() {
        let actor = with_state(|state| state.playback.actor(0)).unwrap();
        let other_actor = with_state(|state| state.playback.actor(2)).unwrap();
        let batch = vec![
            "first_blood".into(),
            "combo.2".into(),
            "streak.2".into(),
            "streak.1".into(),
            "headshot_streak.1".into(),
            "headshot".into(),
            "kill".into(),
        ];

        // Exclusive: plays only first_blood, advances kill cursor for no one.
        EMISSIONS.lock().unwrap().clear();
        dispatch_death_batch(actor, &batch, true);
        assert_eq!(*EMISSIONS.lock().unwrap(), [("FB".into(), vec![0, 1, 2])]);

        // Stacked: plays each distinct dimension once, suppresses headshot fallback when headshot_streak.1 exists.
        EMISSIONS.lock().unwrap().clear();
        dispatch_death_batch(actor, &batch, false);
        assert_eq!(
            *EMISSIONS.lock().unwrap(),
            [
                ("FB".into(), vec![0, 1, 2]),
                ("C2".into(), vec![0, 1, 2]),
                ("S2".into(), vec![0, 1, 2]),
                ("HS1".into(), vec![0, 1, 2]),
                ("K1".into(), vec![0, 1, 2]),
            ]
        );

        // Next headshot_streak.2 is unconfigured, so fallback headshot pool triggers; kill advances to K2 for slot 0,
        // while slot 2 starts fresh at K1.
        let batch_slot0_hs2 = vec!["headshot_streak.2".into(), "headshot".into(), "kill".into()];
        EMISSIONS.lock().unwrap().clear();
        dispatch_death_batch(actor, &batch_slot0_hs2, false);
        dispatch_death_batch(other_actor, &[String::from("kill")], false);
        assert_eq!(
            *EMISSIONS.lock().unwrap(),
            [
                ("HSFallback".into(), vec![0, 1, 2]),
                ("K2".into(), vec![0, 1, 2]),
                ("K1".into(), vec![0, 1, 2]),
            ]
        );
    }

    #[test]
    fn explicitly_muted_headshot_stops_its_fallback_but_not_independent_cues() {
        with_player_test_state(
            r#"{"workshop":{
                "id":1,"events":"soundevents/test.vsndevts",
                "resources":{"UnloadedHeadshot":"sounds/test.vsnd"}
            },"announcements":{
                "headshot_streak":{
                    "1":{"clips":[]},
                    "2":{"clips":["UnloadedHeadshot"]},
                    "3":{"audience":"actor","clips":["PersonalHeadshot"]}
                },
                "headshot":{"clips":["GenericHeadshot"]},
                "kill":{"clips":["Kill"]}
            }}"#,
            || {
                let actor = with_state(|state| state.playback.actor(0)).unwrap();
                let batch = ["headshot_streak.1", "headshot", "kill"].map(str::to_owned);
                EMISSIONS.lock().unwrap().clear();
                dispatch_death_batch(actor, &batch, true);
                assert!(EMISSIONS.lock().unwrap().is_empty());

                dispatch_death_batch(actor, &batch, false);
                assert_eq!(*EMISSIONS.lock().unwrap(), [("Kill".into(), vec![0, 1, 2])]);

                EMISSIONS.lock().unwrap().clear();
                let unavailable = ["headshot_streak.2", "headshot", "kill"].map(str::to_owned);
                dispatch_death_batch(actor, &unavailable, false);
                assert_eq!(
                    *EMISSIONS.lock().unwrap(),
                    [
                        ("GenericHeadshot".into(), vec![0, 1, 2]),
                        ("Kill".into(), vec![0, 1, 2])
                    ]
                );

                EMISSIONS.lock().unwrap().clear();
                with_state(|state| state.preferences.toggle(1001).1.unwrap());
                let personal = ["headshot_streak.3", "headshot", "kill"].map(str::to_owned);
                dispatch_death_batch(actor, &personal, false);
                assert_eq!(*EMISSIONS.lock().unwrap(), [("Kill".into(), vec![1, 2])]);
            },
        );
    }

    #[test]
    fn death_and_disconnect_preserve_earned_broadcasts_without_reusing_the_actors_rotation() {
        static TICK: AtomicI32 = AtomicI32::new(0);
        static EXCLUSIVE: AtomicBool = AtomicBool::new(false);
        static A_ONLINE: AtomicBool = AtomicBool::new(true);
        const EXCLUSIVE_HANDLE: u64 = 42;
        const A: usize = 0;
        const B: usize = 1;

        unsafe extern "C" fn death_slot(event: usize, key: &Str) -> i32 {
            if key.as_str() == "attacker" {
                (event / 10) as i32 - 1
            } else {
                (event % 10) as i32
            }
        }
        unsafe extern "C" fn tick() -> i32 {
            TICK.load(Ordering::Relaxed)
        }
        unsafe extern "C" fn time() -> f32 {
            TICK.load(Ordering::Relaxed) as f32
        }
        unsafe extern "C" fn no_game_rules() -> usize {
            0
        }
        unsafe extern "C" fn exclusive_convar(handle: u64) -> bool {
            handle == EXCLUSIVE_HANDLE && EXCLUSIVE.load(Ordering::Relaxed)
        }
        unsafe extern "C" fn team(slot: i32) -> CSTeam {
            if slot % 2 == 0 { CSTeam::T } else { CSTeam::CT }
        }
        unsafe extern "C" fn connected(slot: i32) -> bool {
            (slot != A as i32 || A_ONLINE.load(Ordering::Relaxed)) && unsafe { in_game(slot) }
        }
        unsafe extern "C" fn headshot(_: usize, _: &Str) -> bool {
            false
        }
        unsafe extern "C" fn weapon(_: usize, _: &Str) -> Str {
            Str::from_str("ak47")
        }

        with_player_test_state(
            r#"{"shutdown_min_streak":2,
            "weapons":{"ak47":{"order":"sequential","clips":["G1","G2","G3","G4","G5","G6"]}},
            "announcements":{
                "first_blood":{"clips":["FB"]},
                "kill":{"order":"actor_sequential","audience":"all","clips":["K1","K2","K3"]},
                "streak":{"1":{"clips":["S1"]},"2":{"clips":["S2"]},"3":{"audience":"actor","clips":["S3"]}},
                "streak_shutdown":{"clips":["End"]}
            }}"#,
            || {
                unsafe {
                    s2sdk::__s2sdk_IsClientInGame = Some(connected);
                    s2sdk::__s2sdk_GetEventPlayerSlot = Some(death_slot);
                    s2sdk::__s2sdk_GetEventBool = Some(headshot);
                    s2sdk::__s2sdk_GetEventString = Some(weapon);
                    s2sdk::__s2sdk_GetClientTeam = Some(team);
                    s2sdk::__s2sdk_GetGameRules = Some(no_game_rules);
                    s2sdk::__s2sdk_GetGameTickCount = Some(tick);
                    s2sdk::__s2sdk_GetGameTime = Some(time);
                    s2sdk::__s2sdk_GetConVarBool = Some(exclusive_convar);
                }
                with_state(|state| state.exclusive_convar = EXCLUSIVE_HANDLE);
                let queue = |tick, kills: &[(usize, usize)]| {
                    TICK.store(tick, Ordering::Relaxed);
                    for &(killer, victim) in kills {
                        let event = (killer + 1) * 10 + victim;
                        unsafe { on_event(&Str::from_str("player_death"), event, false) };
                    }
                };
                let settle = |tick| {
                    TICK.store(tick, Ordering::Relaxed);
                    unsafe { on_game_frame(false, false, false) };
                    std::mem::take(&mut *EMISSIONS.lock().unwrap())
                };
                let fire = |tick, kills: &[(usize, usize)]| {
                    queue(tick, kills);
                    settle(tick + 1)
                        .into_iter()
                        .map(|(clip, _)| clip)
                        .collect::<Vec<_>>()
                };
                EMISSIONS.lock().unwrap().clear();

                assert_eq!(fire(10, &[(A, 3)]), ["FB", "S1", "G1", "K1"]);
                assert_eq!(fire(20, &[(B, 2)]), ["S1", "G2", "K1"]);
                assert_eq!(
                    fire(30, &[(A, 3), (B, A)]),
                    ["S2", "G3", "K2", "S2", "End", "G4", "K2"]
                );
                // A is back in play; B did not die and the weapon playlist is global.
                assert_eq!(fire(40, &[(A, 3)]), ["S1", "G5", "K1"]);
                assert_eq!(fire(50, &[(B, 2)]), ["S3", "G6", "K3"]);
                EXCLUSIVE.store(true, Ordering::Relaxed);
                assert_eq!(fire(60, &[(A, 3)]), ["S2"]);
                EXCLUSIVE.store(false, Ordering::Relaxed);

                // A's slot is reused before the next frame. Its private notice must not go
                // to the replacement, but its world broadcasts still use its old rotation.
                queue(70, &[(A, 3), (B, 2)]);
                A_ONLINE.store(false, Ordering::Relaxed);
                unsafe { on_event(&Str::from_str("player_disconnect"), 10 + A, false) };
                assert!(EMISSIONS.lock().unwrap().is_empty());
                A_ONLINE.store(true, Ordering::Relaxed);
                assert_eq!(
                    settle(71),
                    ["G1", "K2", "G2", "K1"].map(|clip| (clip.to_owned(), vec![0, 1, 2]))
                );
                assert_eq!(fire(80, &[(A, 3)]), ["S1", "G3", "K1"]);
                assert_eq!(fire(90, &[(B, 2)]), ["G4", "K2"]);

                // First blood is already earned, so listeners still get it exactly once.
                EXCLUSIVE.store(true, Ordering::Relaxed);
                unsafe { on_event(&Str::from_str("round_prestart"), 1, false) };
                queue(100, &[(A, 3)]);
                A_ONLINE.store(false, Ordering::Relaxed);
                unsafe { on_event(&Str::from_str("player_disconnect"), 10 + A, false) };
                assert!(EMISSIONS.lock().unwrap().is_empty());
                assert_eq!(settle(101), [("FB".into(), vec![1, 2])]);
                assert_eq!(fire(110, &[(B, 2)]), ["G5"]);
                A_ONLINE.store(true, Ordering::Relaxed);
                unsafe {
                    s2sdk::__s2sdk_GetEventPlayerSlot = None;
                    s2sdk::__s2sdk_GetEventBool = None;
                    s2sdk::__s2sdk_GetEventString = None;
                    s2sdk::__s2sdk_GetClientTeam = None;
                    s2sdk::__s2sdk_GetGameRules = None;
                    s2sdk::__s2sdk_GetGameTickCount = None;
                    s2sdk::__s2sdk_GetGameTime = None;
                    s2sdk::__s2sdk_GetConVarBool = None;
                }
            },
        );
    }

    #[test]
    fn sound_off_and_stop_command_stop_only_that_client_and_tactical_broadcast_bypasses_mute() {
        static STOP_MSGS: Mutex<Vec<(i32, u32, i32)>> = Mutex::new(Vec::new());
        static NEXT_MSG: AtomicI32 = AtomicI32::new(1);
        static PENDING: Mutex<Vec<(usize, i32, u32, i32)>> = Mutex::new(Vec::new());
        static REPLIES: Mutex<Vec<(i32, String)>> = Mutex::new(Vec::new());
        unsafe extern "C" fn find_msg(name: &Str) -> i16 {
            if name.as_str() == "CMsgSosStopSoundEventHash" {
                212
            } else {
                0
            }
        }
        unsafe extern "C" fn create_msg(id: i16) -> usize {
            assert_eq!(id, 212);
            NEXT_MSG.fetch_add(1, Ordering::Relaxed) as usize
        }
        unsafe extern "C" fn add_recipient(msg: usize, slot: i32) {
            PENDING.lock().unwrap().push((msg, slot, 0, -1));
        }
        unsafe extern "C" fn set_u32(msg: usize, field: &Str, value: u32) -> bool {
            if field.as_str() != "soundevent_hash" {
                return false;
            }
            if let Some(entry) = PENDING.lock().unwrap().iter_mut().find(|e| e.0 == msg) {
                entry.2 = value;
                return true;
            }
            false
        }
        unsafe extern "C" fn set_i32(msg: usize, field: &Str, value: i32) -> bool {
            if field.as_str() != "source_entity_index" {
                return false;
            }
            if let Some(entry) = PENDING.lock().unwrap().iter_mut().find(|e| e.0 == msg) {
                entry.3 = value;
                return true;
            }
            false
        }
        unsafe extern "C" fn send_msg(msg: usize) {
            if let Some((_, slot, hash, ent)) =
                PENDING.lock().unwrap().iter().copied().find(|e| e.0 == msg)
            {
                STOP_MSGS.lock().unwrap().push((slot, hash, ent));
            }
        }
        unsafe extern "C" fn destroy_msg(msg: usize) {
            PENDING.lock().unwrap().retain(|e| e.0 != msg);
        }
        unsafe extern "C" fn lang(_: i32) -> Str {
            Str::from_str("en")
        }
        unsafe extern "C" fn reply(_: ConCommandContext, slot: i32, text: &Str) {
            REPLIES
                .lock()
                .unwrap()
                .push((slot, text.as_str().to_owned()));
        }
        let cfg = r#"{
            "announcements":{"round_start":{"clips":["BgmTrack"]}},
            "funrounds":{"tactical":{"nuke_warning":{"spatial":false,"clips":["NukeWarn"]}}}
        }"#;
        with_player_test_state(cfg, || {
            unsafe {
                s2sdk::__s2sdk_UserMessageFindMessageIdByName = Some(find_msg);
                s2sdk::__s2sdk_UserMessageCreateFromId = Some(create_msg);
                s2sdk::__s2sdk_UserMessageAddRecipient = Some(add_recipient);
                s2sdk::__s2sdk_PbSetUInt32 = Some(set_u32);
                s2sdk::__s2sdk_PbSetInt32 = Some(set_i32);
                s2sdk::__s2sdk_UserMessageSend = Some(send_msg);
                s2sdk::__s2sdk_UserMessageDestroy = Some(destroy_msg);
                s2sdk::__s2sdk_GetClientLanguageCode = Some(lang);
                s2sdk::__s2sdk_ReplyToCommand = Some(reply);
            }
            EMISSIONS.lock().unwrap().clear();
            STOP_MSGS.lock().unwrap().clear();
            REPLIES.lock().unwrap().clear();

            assert!(dispatch(["round_start"], Target::All));
            assert!(BroadcastCue(
                &Str::from_str("funrounds.tactical.nuke_warning"),
                0
            ));

            // !stop sends stop only to slot 0 and only for the non-tactical sound, without muting.
            assert_eq!(stop_sound(0, ConCommandContext::Chat), ResultType::Handled);
            assert_eq!(
                *STOP_MSGS.lock().unwrap(),
                [(0, playback::sound_event_hash("BgmTrack"), 0)]
            );
            assert!(with_state(|s| s.preferences.enabled(1001)).unwrap());

            // Toggling !sound OFF for slot 1 stops slot 1's active non-tactical sound immediately.
            EMISSIONS.lock().unwrap().clear();
            STOP_MSGS.lock().unwrap().clear();
            assert!(dispatch(["round_start"], Target::All));
            assert_eq!(
                toggle_sound(1, ConCommandContext::Chat),
                ResultType::Handled
            );
            assert_eq!(
                *STOP_MSGS.lock().unwrap(),
                [(1, playback::sound_event_hash("BgmTrack"), 0)]
            );
            assert!(!with_state(|s| s.preferences.enabled(1002)).unwrap());

            // Non-spatial tactical broadcast still reaches muted slot 1.
            EMISSIONS.lock().unwrap().clear();
            assert!(BroadcastCue(
                &Str::from_str("funrounds.tactical.nuke_warning"),
                0
            ));
            assert_eq!(
                *EMISSIONS.lock().unwrap(),
                [("NukeWarn".into(), vec![0, 1, 2])]
            );

            // Regular announcements skip muted slot 1.
            EMISSIONS.lock().unwrap().clear();
            assert!(dispatch(["round_start"], Target::All));
            assert_eq!(
                *EMISSIONS.lock().unwrap(),
                [("BgmTrack".into(), vec![0, 2])]
            );

            unsafe {
                s2sdk::__s2sdk_UserMessageFindMessageIdByName = None;
                s2sdk::__s2sdk_UserMessageCreateFromId = None;
                s2sdk::__s2sdk_UserMessageAddRecipient = None;
                s2sdk::__s2sdk_PbSetUInt32 = None;
                s2sdk::__s2sdk_PbSetInt32 = None;
                s2sdk::__s2sdk_UserMessageSend = None;
                s2sdk::__s2sdk_UserMessageDestroy = None;
                s2sdk::__s2sdk_GetClientLanguageCode = None;
                s2sdk::__s2sdk_ReplyToCommand = None;
            }
        });
    }

    #[test]
    fn stop_uses_command_listener_preserves_console_stop_and_retries_listener_removal() {
        let _lock = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        crate::test_support::init_plugify_values();
        static LISTENER_ADDED: AtomicBool = AtomicBool::new(false);
        static CONSOLE_ADDED: AtomicBool = AtomicBool::new(false);
        static REMOVE_LISTENER_SUCCEEDS: AtomicBool = AtomicBool::new(false);
        static REMOVE_LISTENER_CALLS: AtomicBool = AtomicBool::new(false);
        unsafe extern "C" fn add_listener(
            name: &Str,
            _cb: s2sdk::ConCommandCallback,
            mode: HookMode,
        ) -> bool {
            if name.as_str() == STOP_COMMAND && mode == HookMode::Pre {
                LISTENER_ADDED.store(true, Ordering::SeqCst);
                true
            } else {
                false
            }
        }
        unsafe extern "C" fn add_console(
            _name: &Str,
            _desc: &Str,
            _flags: ConVarFlag,
            _cb: s2sdk::ConCommandCallback,
            _mode: HookMode,
        ) -> bool {
            CONSOLE_ADDED.store(true, Ordering::SeqCst);
            false
        }
        unsafe extern "C" fn remove_listener(
            name: &Str,
            _cb: s2sdk::ConCommandCallback,
            mode: HookMode,
        ) -> bool {
            REMOVE_LISTENER_CALLS.store(true, Ordering::SeqCst);
            name.as_str() == STOP_COMMAND
                && mode == HookMode::Pre
                && REMOVE_LISTENER_SUCCEEDS.load(Ordering::SeqCst)
        }
        LISTENER_ADDED.store(false, Ordering::SeqCst);
        CONSOLE_ADDED.store(false, Ordering::SeqCst);
        REMOVE_LISTENER_SUCCEEDS.store(false, Ordering::SeqCst);
        REMOVE_LISTENER_CALLS.store(false, Ordering::SeqCst);
        unsafe {
            s2sdk::__s2sdk_AddCommandListener = Some(add_listener);
            s2sdk::__s2sdk_RemoveCommandListener = Some(remove_listener);
            s2sdk::__s2sdk_AddConsoleCommand = Some(add_console);
            s2sdk::__s2sdk_GetMaxClients = Some(max_clients);
        }
        let registration = register_stop_command();
        assert_eq!(registration, StopRegistration::Listener);
        assert!(LISTENER_ADDED.load(Ordering::SeqCst));
        assert!(!CONSOLE_ADDED.load(Ordering::SeqCst));

        let dir = tempfile::tempdir().unwrap();
        let prefs_path = dir.path().join("prefs.json");
        *STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(State {
            thread: thread::current().id(),
            playback: Playback::new(Config::parse("{}").unwrap()).unwrap(),
            preferences: Preferences::new(prefs_path, true),
            combat: Combat::default(),
            warmup_combat: Combat::default(),
            teammates_are_enemies: 0,
            exclusive_convar: 0,
            cvar_map: None,
            live: true,
            closing: false,
            lifecycle_hooks: Vec::new(),
            hooks: Vec::new(),
            sound_registered: false,
            stop_registration: registration,
            precache: false,
            pending_round_start: None,
            special_round_bgm_tick: None,
            observer_schema: ObserverSchema::default(),
        });
        assert_eq!(
            stop_sound(-1, ConCommandContext::Console),
            ResultType::Continue
        );
        assert!(end().is_err());
        assert!(REMOVE_LISTENER_CALLS.load(Ordering::SeqCst));
        assert_eq!(
            STATE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(|s| s.stop_registration),
            Some(StopRegistration::Listener)
        );
        REMOVE_LISTENER_SUCCEEDS.store(true, Ordering::SeqCst);
        assert!(end().is_ok());
        assert!(STATE.lock().unwrap_or_else(|e| e.into_inner()).is_none());
        unsafe {
            s2sdk::__s2sdk_AddCommandListener = None;
            s2sdk::__s2sdk_RemoveCommandListener = None;
            s2sdk::__s2sdk_AddConsoleCommand = None;
            s2sdk::__s2sdk_GetMaxClients = None;
        }
    }
}
