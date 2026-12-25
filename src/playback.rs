// Copyright (C) 2026 Mai Ooizumi
// SPDX-License-Identifier: AGPL-3.0-or-later

use crate::{
    Actor,
    playlist::{Audience, Config, Order, Playlist, clip_available},
    s2sdk, with_state,
};
use plugify::{Arr, Str, Vec3};
use rand::{SeedableRng, rngs::StdRng};
use s2sdk::CSTeam;
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

#[derive(Clone, Copy)]
pub(crate) enum Target {
    Event(i32),
    Combat(Actor),
    Client(i32),
    All,
    Team(CSTeam),
    Spatial {
        source: i32,
        distance_cap: f32,
        tactical: bool,
    },
}

impl Target {
    fn tactical(self) -> bool {
        matches!(self, Self::Spatial { tactical: true, .. })
    }

    fn audience(self, audience: Audience, event_actor: Option<i32>) -> Option<i32> {
        match self {
            Self::Event(_) | Self::Combat(_) if audience == Audience::Actor => {
                Some(event_actor.unwrap_or(-1))
            }
            Self::Client(slot) => Some(slot),
            _ => None,
        }
    }

    fn event_actor(self, playback: &Playback) -> Option<i32> {
        match self {
            Self::Event(slot) => Some(slot),
            Self::Combat(actor) if playback.actor(actor.slot) == actor => Some(actor.slot),
            _ => None,
        }
    }

    fn cursor_scope(self, playback: &Playback) -> CursorScope {
        match self {
            Self::Combat(actor) => CursorScope::Actor(actor),
            Self::Event(slot) | Self::Client(slot) => CursorScope::Actor(playback.actor(slot)),
            Self::Spatial { source, .. } => CursorScope::Entity(source),
            Self::All | Self::Team(_) => CursorScope::Global,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum CursorScope {
    Global,
    Actor(Actor),
    Entity(i32),
}

enum ListenerKind {
    Player,
    Cstv,
}

const MAX_TRACKED_CLIENT_SOUNDS: usize = 32;
const SOS_STOP_SOUND_EVENT_HASH: &str = "CMsgSosStopSoundEventHash";
const ENTITY_INDEX_MASK: u32 = 0x7FFF;

#[derive(Default)]
struct Tracks {
    // StopSound addresses an entity and event; each event has only one current cue owner.
    entity: HashMap<i32, HashMap<String, String>>,
    world: BTreeSet<String>,
    // Per-recipient non-tactical sound history for isolated `!sound` off / `!stop`.
    per_client: HashMap<i32, Vec<(i32, String)>>,
}

impl Tracks {
    fn record_client(&mut self, slot: i32, source: i32, event: &str) {
        if source == -1 {
            return;
        }
        let entries = self.per_client.entry(slot).or_default();
        entries.retain(|(existing_source, existing_event)| {
            !(*existing_source == source && existing_event == event)
        });
        if entries.len() >= MAX_TRACKED_CLIENT_SOUNDS {
            entries.remove(0);
        }
        entries.push((source, event.to_owned()));
    }
}

/// Source 2 MurmurHash2 lowercase soundevent hash (`SEED = 0x5352_4332`).
pub(crate) fn sound_event_hash(name: &str) -> u32 {
    const M: u32 = 0x5bd1_e995;
    const R: u32 = 24;
    const SEED: u32 = 0x5352_4332;
    let bytes = name.as_bytes();
    let len = bytes.len();
    let mut h = SEED ^ (len as u32);
    let mut i = 0;
    while i + 4 <= len {
        let mut k = (bytes[i].to_ascii_lowercase() as u32)
            | ((bytes[i + 1].to_ascii_lowercase() as u32) << 8)
            | ((bytes[i + 2].to_ascii_lowercase() as u32) << 16)
            | ((bytes[i + 3].to_ascii_lowercase() as u32) << 24);
        k = k.wrapping_mul(M);
        k ^= k >> R;
        k = k.wrapping_mul(M);
        h = h.wrapping_mul(M);
        h ^= k;
        i += 4;
    }
    let rem = len - i;
    if rem == 3 {
        h ^= (bytes[i + 2].to_ascii_lowercase() as u32) << 16;
    }
    if rem >= 2 {
        h ^= (bytes[i + 1].to_ascii_lowercase() as u32) << 8;
    }
    if rem >= 1 {
        h ^= bytes[i].to_ascii_lowercase() as u32;
        h = h.wrapping_mul(M);
    }
    h ^= h >> 13;
    h = h.wrapping_mul(M);
    h ^= h >> 15;
    h
}

pub(crate) struct Playback {
    pub config: Arc<Config>,
    pub mounted: BTreeSet<String>,
    next: HashMap<(CursorScope, String), usize>,
    actor_generations: HashMap<i32, u64>,
    actor_reset_ticks: HashMap<Actor, i32>,
    rng: StdRng,
    tracks: Tracks,
}

impl Playback {
    pub fn new(config: Config) -> Result<Self, Box<dyn std::error::Error>> {
        Ok(Self {
            config: Arc::new(config),
            mounted: BTreeSet::new(),
            next: HashMap::new(),
            actor_generations: HashMap::new(),
            actor_reset_ticks: HashMap::new(),
            rng: StdRng::try_from_rng(&mut rand::rngs::SysRng)?,
            tracks: Tracks::default(),
        })
    }

    pub fn tactical_ready(&self, name: &str) -> bool {
        name.starts_with("funrounds.tactical.")
            && self
                .config
                .playlists
                .get(name)
                .is_some_and(|list| self.has_clip(list))
    }

    fn has_clip(&self, list: &Playlist) -> bool {
        list.clips
            .iter()
            .any(|clip| clip_available(clip, self.config.workshop.as_ref(), &self.mounted))
    }

    pub fn reset_map(&mut self) {
        self.next.clear();
        self.actor_generations.clear();
        self.actor_reset_ticks.clear();
        self.mounted.clear();
        self.tracks = Tracks::default();
    }

    pub fn actor(&self, slot: i32) -> Actor {
        Actor {
            slot,
            generation: self
                .actor_generations
                .get(&slot)
                .copied()
                .unwrap_or_default(),
        }
    }

    pub fn actor_disconnected(&mut self, actor: Actor, last_batch: Option<i32>) {
        self.actor_generations
            .insert(actor.slot, actor.generation + 1);
        self.tracks.per_client.remove(&actor.slot);
        if let Some(tick) = last_batch {
            // The disconnected actor can still own world cues, but no longer has a listener slot.
            self.actor_reset_ticks.insert(actor, tick);
        } else {
            self.actor_reset_ticks.remove(&actor);
            self.next
                .retain(|(scope, _), _| *scope != CursorScope::Actor(actor));
        }
    }

    pub fn actor_died(&mut self, slot: i32, tick: i32) {
        self.actor_reset_ticks.insert(self.actor(slot), tick);
    }

    pub fn finish_actor_resets_before(&mut self, tick: i32) {
        self.finish_actor_resets(|reset_tick| *reset_tick < tick);
    }

    pub fn cancel_pending_actor_resets(&mut self) {
        self.finish_actor_resets(|_| true);
    }

    fn finish_actor_resets(&mut self, settled: impl Fn(&i32) -> bool) {
        if self.actor_reset_ticks.is_empty() {
            return;
        }
        self.next.retain(|(scope, _), _| {
            let CursorScope::Actor(actor) = scope else {
                return true;
            };
            !self.actor_reset_ticks.get(actor).is_some_and(&settled)
        });
        self.actor_reset_ticks
            .retain(|_, reset_tick| !settled(reset_tick));
    }

    pub fn forget_entity(&mut self, handle: i32) {
        self.tracks.entity.remove(&handle);
        self.tracks.per_client.retain(|_, entries| {
            entries.retain(|(source, _)| *source != handle);
            !entries.is_empty()
        });
        if !self.next.is_empty() {
            self.next
                .retain(|(scope, _), _| *scope != CursorScope::Entity(handle));
        }
    }

    pub fn take_interruptible(&mut self) -> BTreeSet<String> {
        let world = std::mem::take(&mut self.tracks.world);
        if !world.is_empty() {
            self.tracks.per_client.retain(|_, entries| {
                entries.retain(|(_, event)| !world.contains(event));
                !entries.is_empty()
            });
        }
        world
    }

    fn take_spatial(&mut self, name: &str, source: i32) -> Option<String> {
        let events = self.tracks.entity.get_mut(&source)?;
        let event = events.extract_if(|_, cue| cue == name).next();
        if events.is_empty() {
            self.tracks.entity.remove(&source);
        }
        let event = event.map(|(event, _)| event);
        if let Some(ref stopped) = event {
            self.tracks.per_client.retain(|_, entries| {
                entries.retain(|(src, ev)| !(*src == source && ev == stopped));
                !entries.is_empty()
            });
        }
        event
    }

    fn prepare_event(
        &mut self,
        name: &str,
        list: &Playlist,
        has_recipients: bool,
        source: Option<i32>,
        scope: CursorScope,
    ) -> (Option<String>, Option<String>) {
        let previous = source.and_then(|source| self.take_spatial(name, source));
        let effective_scope = match list.order {
            Order::ActorSequential => scope,
            Order::Sequential | Order::Random => CursorScope::Global,
        };
        let event = has_recipients.then(|| {
            let mut dummy = 0;
            let next = if list.order == Order::Random {
                &mut dummy
            } else {
                self.next.entry((effective_scope, name.into())).or_default()
            };
            list.pick(
                self.config.workshop.as_ref(),
                &self.mounted,
                next,
                &mut self.rng,
            )
            .map(str::to_owned)
        });
        (event.flatten(), previous)
    }

    pub fn take_all_tracks(&mut self) -> (BTreeSet<String>, Vec<(i32, String)>) {
        let world = self.take_interruptible();
        let spatial = self
            .tracks
            .entity
            .drain()
            .flat_map(|(source, events)| events.into_keys().map(move |event| (source, event)))
            .collect();
        self.tracks.per_client.clear();
        (world, spatial)
    }

    pub fn take_client_tracks(
        &mut self,
        slot: i32,
        world_source: Option<i32>,
    ) -> Vec<(i32, String)> {
        let mut entries = self.tracks.per_client.remove(&slot).unwrap_or_default();
        if let Some(source) = world_source {
            for event in &self.tracks.world {
                if !entries
                    .iter()
                    .any(|(src, ev)| *src == source && ev == event)
                {
                    entries.push((source, event.clone()));
                }
            }
        }
        entries
    }
}

fn stop_user_message_imports_ready() -> bool {
    unsafe {
        std::ptr::addr_of!(s2sdk::__s2sdk_UserMessageFindMessageIdByName)
            .read()
            .is_some()
            && std::ptr::addr_of!(s2sdk::__s2sdk_UserMessageCreateFromId)
                .read()
                .is_some()
            && std::ptr::addr_of!(s2sdk::__s2sdk_UserMessageDestroy)
                .read()
                .is_some()
            && std::ptr::addr_of!(s2sdk::__s2sdk_UserMessageSend)
                .read()
                .is_some()
            && std::ptr::addr_of!(s2sdk::__s2sdk_UserMessageAddRecipient)
                .read()
                .is_some()
            && std::ptr::addr_of!(s2sdk::__s2sdk_PbSetInt32)
                .read()
                .is_some()
            && std::ptr::addr_of!(s2sdk::__s2sdk_PbSetUInt32)
                .read()
                .is_some()
    }
}

/// Stop every tracked non-tactical sound currently playing for `slot` only,
/// using `CMsgSosStopSoundEventHash` so other listeners are unaffected.
pub(crate) fn stop_client_sounds(slot: i32) -> usize {
    let world_source = world();
    let entries = with_state(|state| state.playback.take_client_tracks(slot, world_source))
        .unwrap_or_default();
    if entries.is_empty() || !stop_user_message_imports_ready() {
        return 0;
    }
    let message_id =
        s2sdk::UserMessageFindMessageIdByName(&Str::from_str(SOS_STOP_SOUND_EVENT_HASH));
    if message_id <= 0 {
        plugify::warning!(
            "imomoe_sounds: {SOS_STOP_SOUND_EVENT_HASH} unavailable; cannot stop client sounds"
        );
        return 0;
    }
    let hash_field = Str::from_str("soundevent_hash");
    let source_field = Str::from_str("source_entity_index");
    let mut stopped = 0;
    for (source, event) in entries {
        if source == -1 {
            continue;
        }
        let msg = s2sdk::UserMessageCreateFromId(message_id);
        if msg == 0 {
            continue;
        }
        s2sdk::UserMessageAddRecipient(msg, slot);
        let entity_index = ((source as u32) & ENTITY_INDEX_MASK) as i32;
        if s2sdk::PbSetUInt32(msg, &hash_field, sound_event_hash(&event))
            && s2sdk::PbSetInt32(msg, &source_field, entity_index)
        {
            s2sdk::UserMessageSend(msg);
            stopped += 1;
        }
        s2sdk::UserMessageDestroy(msg);
    }
    stopped
}

pub(crate) fn stop_tracks((world, spatial): (BTreeSet<String>, Vec<(i32, String)>)) {
    stop_world(world);
    for (source, event) in spatial {
        stop_if_valid(source, &event);
    }
}

fn exists(path: &str) -> bool {
    // ReadFileVPK carries compiled binary data in a Plugify string.
    !s2sdk::ReadFileVPK(&Str::from_str(&format!("{path}_c")), &Str::from_str("GAME")).is_empty()
}

pub(crate) fn precache(config: &Config) -> BTreeSet<String> {
    let mut ready = BTreeSet::new();
    let Some(pack) = &config.workshop else {
        return ready;
    };
    if !s2sdk::GetServerAddons().as_slice().contains(&pack.id) {
        plugify::warning!(
            "imomoe_sounds: add Workshop item {} to s2_extra_addons; custom clips disabled",
            pack.id
        );
        return ready;
    }
    if pack.events == "soundevents/soundevents_addon.vsndevts" {
        plugify::warning!(
            "imomoe_sounds: '{}' can be shadowed by community/Workshop maps (e.g. ar_pool_day); prefer a unique soundevents/*.vsndevts filename",
            pack.events
        );
    }
    if !exists(&pack.events) {
        plugify::warning!(
            "imomoe_sounds: {}_c unavailable; custom clips disabled",
            pack.events
        );
        return ready;
    }
    s2sdk::Precache(&Str::from_str(&pack.events));
    // A sound-event file may refer to assets shared by several cues.
    let mut files = HashMap::new();
    for (event, path) in &pack.resources {
        let exists = *files.entry(path).or_insert_with(|| {
            if exists(path) {
                s2sdk::Precache(&Str::from_str(path));
                true
            } else {
                plugify::warning!(
                    "imomoe_sounds: {}_c unavailable; affected clips disabled",
                    path
                );
                false
            }
        });
        if exists {
            ready.insert(event.clone());
        }
    }
    ready
}

fn world() -> Option<i32> {
    let handle = s2sdk::EntIndexToEntHandle(0);
    (handle != -1).then_some(handle)
}

fn stop_if_valid(source: i32, event: &str) -> bool {
    if !s2sdk::IsValidEntHandle(source) {
        return false;
    }
    s2sdk::StopSound(source, &Str::from_str(event));
    true
}

pub(crate) fn stop_world(events: BTreeSet<String>) {
    if !events.is_empty()
        && let Some(source) = world()
    {
        for event in events {
            s2sdk::StopSound(source, &Str::from_str(&event));
        }
    }
}

pub(crate) fn stop_spatial(name: &str, source: i32) -> bool {
    let event = with_state(|state| state.playback.take_spatial(name, source)).flatten();
    event.is_some_and(|event| stop_if_valid(source, &event))
}

fn listener_kind(slot: i32, team: Option<CSTeam>, include_cstv: bool) -> Option<ListenerKind> {
    if !s2sdk::IsClientInGame(slot) {
        return None;
    }
    if team.is_some_and(|team| s2sdk::GetClientTeam(slot) != team) {
        return None;
    }
    if s2sdk::IsFakeClient(slot) {
        return (include_cstv && s2sdk::IsClientSourceTV(slot)).then_some(ListenerKind::Cstv);
    }
    Some(ListenerKind::Player)
}

fn near(source: Vec3, target: Vec3, distance: f32) -> bool {
    let delta = source - target;
    let x = f64::from(delta.x);
    let y = f64::from(delta.y);
    let z = f64::from(delta.z);
    let distance = f64::from(distance);
    x * x + y * y + z * z <= distance * distance
}

fn cap(requested: f32, configured: Option<f32>) -> Option<f32> {
    match (requested, configured) {
        (0.0, distance) => distance,
        (requested, Some(distance)) => Some(requested.min(distance)),
        (requested, None) => Some(requested),
    }
}

fn finish_prepared_event(
    (event, previous): (Option<String>, Option<String>),
    source: Option<i32>,
    stop: impl FnOnce(i32, &str),
) -> Option<String> {
    if let (Some(source), Some(previous)) = (source, previous) {
        stop(source, &previous);
    }
    event
}

pub(crate) fn dispatch<'a>(names: impl IntoIterator<Item = &'a str>, target: Target) -> bool {
    // Check lifecycle/thread before touching any SDK binding.
    let Some((config, observer_schema, event_actor, scope)) = with_state(|state| {
        state.live.then(|| {
            (
                state.playback.config.clone(),
                state.observer_schema,
                target.event_actor(&state.playback),
                target.cursor_scope(&state.playback),
            )
        })
    })
    .flatten() else {
        return false;
    };
    let team = match target {
        Target::Team(team) => Some(team),
        _ => None,
    };
    let spatial = if let Target::Spatial {
        source,
        distance_cap,
        ..
    } = target
    {
        if !distance_cap.is_finite() || distance_cap < 0.0 || !s2sdk::IsValidEntHandle(source) {
            return false;
        }
        Some((source, distance_cap))
    } else {
        None
    };
    for name in names {
        let Some(list) = config.playlists.get(name) else {
            continue;
        };
        let tactical = name.starts_with("funrounds.tactical.");
        if tactical != target.tactical()
            && !(tactical && matches!(target, Target::All | Target::Team(_)))
        {
            continue;
        }
        if spatial.is_some() != list.spatial {
            continue;
        }

        // An explicitly empty playlist mutes this event, including its lower-priority cues.
        if list.clips.is_empty() {
            return false;
        }

        // Select the highest-priority configured, available playlist before applying
        // per-listener preferences. A muted actor must not change the cue everyone else hears.
        if config.workshop.is_some()
            && !with_state(|state| state.playback.has_clip(list)).unwrap_or(false)
        {
            continue;
        }

        let audience = target.audience(
            if name == "first_blood" {
                Audience::All
            } else {
                list.audience
            },
            event_actor,
        );
        let max = s2sdk::GetMaxClients();
        let slots = match audience {
            Some(slot) if (0..max).contains(&slot) => slot..slot + 1,
            Some(_) => return false,
            None => 0..max,
        };
        let origin = spatial.and_then(|(entity, requested)| {
            cap(requested, list.distance)
                .map(|distance| (s2sdk::GetEntityAbsOrigin(entity), distance))
        });
        let listeners: Vec<_> = slots
            .filter_map(|slot| {
                if let ListenerKind::Cstv =
                    listener_kind(slot, team, audience.is_none() && team.is_none())?
                {
                    return Some((slot, None));
                }
                if spatial.is_some() {
                    let position = crate::listener_origin(slot, &observer_schema)?;
                    if origin.is_some_and(|(source, distance)| !near(source, position, distance)) {
                        return None;
                    }
                }
                Some((slot, (!tactical).then(|| s2sdk::GetClientSteamID64(slot))))
            })
            .collect();
        let Some((recipients, prepared)) = with_state(|state| {
            let recipients: Vec<_> = listeners
                .into_iter()
                .filter_map(|(slot, account)| {
                    account
                        .is_none_or(|id| state.preferences.enabled(id))
                        .then_some(slot)
                })
                .collect();
            let prepared = state.playback.prepare_event(
                name,
                list,
                !recipients.is_empty(),
                spatial.map(|(source, _)| source),
                scope,
            );
            (recipients, prepared)
        }) else {
            return false;
        };
        let Some(event) = finish_prepared_event(
            prepared,
            spatial.map(|(source, _)| source),
            |source, event| {
                stop_if_valid(source, event);
            },
        ) else {
            return false;
        };

        let Some(source) = spatial.map(|(source, _)| source).or_else(world) else {
            return false;
        };
        if !recipients.is_empty() {
            s2sdk::EmitSoundToClient(
                source,
                &Arr::from(recipients.clone()),
                &Str::from_str(&event),
                1.0,
                100.0,
            );
        }
        with_state(|state| {
            if !tactical {
                for &recipient in &recipients {
                    state
                        .playback
                        .tracks
                        .record_client(recipient, source, &event);
                }
            }
            if spatial.is_some() {
                state
                    .playback
                    .tracks
                    .entity
                    .entry(source)
                    .or_default()
                    .insert(event, name.into());
            } else if list.interruptible {
                state.playback.tracks.world.insert(event);
            }
        });
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distance_is_inclusive_uses_z_and_does_not_extend_configured_range() {
        let source = Vec3::new(0., 0., 0.);
        assert!(near(source, Vec3::new(3., 0., 4.), 5.));
        assert!(!near(source, Vec3::new(3., 0., 4.1), 5.));
        assert_eq!(cap(0., Some(1000.)), Some(1000.));
        assert_eq!(cap(600., Some(1000.)), Some(600.));
        assert_eq!(cap(1200., Some(1000.)), Some(1000.));
        assert_eq!(cap(0., None), None);
    }

    #[test]
    fn tactical_readiness_requires_an_available_clip() {
        let config = Config::parse(
            r#"{
          "workshop": {"id": 10, "events": "soundevents/p.vsndevts",
                       "resources": {"Addon.Breath": "sounds/breath.vsnd"}},
          "funrounds": {"tactical": {
              "breath": {"spatial": true, "clips": ["Addon.Breath"]},
              "empty": {"spatial": true, "clips": []}
          }}
        }"#,
        )
        .unwrap();
        let mut playback = Playback::new(config).unwrap();
        assert!(!playback.tactical_ready("funrounds.tactical.breath"));
        playback.mounted.insert("Addon.Breath".into());
        assert!(playback.tactical_ready("funrounds.tactical.breath"));
        assert!(!playback.tactical_ready("funrounds.tactical.empty"));
        assert!(!playback.tactical_ready("missing"));
        playback.reset_map();
        assert!(!playback.tactical_ready("funrounds.tactical.breath"));
    }

    #[test]
    fn empty_spatial_audience_releases_previous_track_without_advancing_playlist() {
        let config = Config::parse(
            r#"{"funrounds":{"tactical":{"breath":{"spatial":true,"clips":["A","B"]}}}}"#,
        )
        .unwrap();
        let mut playback = Playback::new(config).unwrap();
        let config = playback.config.clone();
        let name = "funrounds.tactical.breath";
        let list = &config.playlists[name];
        playback
            .tracks
            .entity
            .entry(12)
            .or_default()
            .insert("old".into(), name.into());

        let prepared = playback.prepare_event(name, list, false, Some(12), CursorScope::Entity(12));
        let mut stopped = None;
        let event = finish_prepared_event(prepared, Some(12), |source, event| {
            stopped = Some((source, event.to_owned()));
        });
        assert_eq!(event, None);
        assert_eq!(stopped, Some((12, "old".into())));
        assert_eq!(playback.take_spatial(name, 12), None);
        assert!(
            !playback
                .next
                .contains_key(&(CursorScope::Entity(12), name.into()))
        );

        let (event, previous) =
            playback.prepare_event(name, list, true, Some(12), CursorScope::Entity(12));
        assert_eq!(event.as_deref(), Some("A"));
        assert_eq!(previous, None);
        let (event, _) =
            playback.prepare_event(name, list, true, Some(12), CursorScope::Entity(12));
        assert_eq!(event.as_deref(), Some("B"));
    }

    #[test]
    fn actor_sequential_tracks_independent_cursors_and_cleans_up_per_scope() {
        let config = Config::parse(
            r#"{
                "announcements": {"kill": {"order": "actor_sequential", "clips": ["K1", "K2", "K3"]}},
                "funrounds": {"tactical": {"breath": {"order": "actor_sequential", "spatial": true, "clips": ["B1", "B2"]}}}
            }"#,
        )
        .unwrap();
        let mut playback = Playback::new(config).unwrap();
        let config = playback.config.clone();
        let kill = &config.playlists["kill"];
        let breath = &config.playlists["funrounds.tactical.breath"];
        let one = playback.actor(1);
        let two = playback.actor(2);

        assert_eq!(
            playback
                .prepare_event("kill", kill, true, None, CursorScope::Actor(one))
                .0
                .as_deref(),
            Some("K1")
        );
        assert_eq!(
            playback
                .prepare_event("kill", kill, true, None, CursorScope::Actor(two))
                .0
                .as_deref(),
            Some("K1")
        );
        assert_eq!(
            playback
                .prepare_event("kill", kill, true, None, CursorScope::Actor(one))
                .0
                .as_deref(),
            Some("K2")
        );
        playback.actor_disconnected(one, None);
        let replacement = playback.actor(1);
        assert_eq!(
            playback
                .prepare_event("kill", kill, true, None, CursorScope::Actor(replacement))
                .0
                .as_deref(),
            Some("K1")
        );
        assert_eq!(
            playback
                .prepare_event("kill", kill, true, None, CursorScope::Actor(two))
                .0
                .as_deref(),
            Some("K2")
        );

        assert_eq!(
            playback
                .prepare_event(
                    "funrounds.tactical.breath",
                    breath,
                    true,
                    Some(100),
                    CursorScope::Entity(100)
                )
                .0
                .as_deref(),
            Some("B1")
        );
        assert_eq!(
            playback
                .prepare_event(
                    "funrounds.tactical.breath",
                    breath,
                    true,
                    Some(200),
                    CursorScope::Entity(200)
                )
                .0
                .as_deref(),
            Some("B1")
        );
        playback.actor_died(1, 10);
        playback.finish_actor_resets_before(11);
        playback.forget_entity(100);
        assert_eq!(
            playback
                .prepare_event(
                    "funrounds.tactical.breath",
                    breath,
                    true,
                    Some(100),
                    CursorScope::Entity(100)
                )
                .0
                .as_deref(),
            Some("B1")
        );
        assert_eq!(
            playback
                .prepare_event(
                    "funrounds.tactical.breath",
                    breath,
                    true,
                    Some(200),
                    CursorScope::Entity(200)
                )
                .0
                .as_deref(),
            Some("B2")
        );
    }

    #[test]
    fn pruning_and_world_bgm_survive_per_client_fifo_eviction() {
        let config = Config::parse(r#"{"announcements":{"bgm":{"clips":["B1"]}}}"#).unwrap();
        let mut playback = Playback::new(config).unwrap();

        playback.tracks.world.insert("bgm_event".into());
        playback.tracks.record_client(3, 1, "bgm_event");
        playback
            .tracks
            .entity
            .entry(10)
            .or_default()
            .insert("spatial_ev".into(), "spatial_cue".into());
        playback.tracks.record_client(3, 10, "spatial_ev");

        // Spatial replacement prunes the superseded event from per_client.
        assert_eq!(
            playback.take_spatial("spatial_cue", 10).as_deref(),
            Some("spatial_ev")
        );
        assert!(
            !playback.tracks.per_client[&3]
                .iter()
                .any(|(s, e)| *s == 10 && e == "spatial_ev")
        );

        // Flood more than MAX_TRACKED_CLIENT_SOUNDS events so bgm_event is evicted from per_client.
        for i in 0..(MAX_TRACKED_CLIENT_SOUNDS + 4) {
            playback.tracks.record_client(3, 50, &format!("sfx_{i}"));
        }
        assert!(
            !playback.tracks.per_client[&3]
                .iter()
                .any(|(_, e)| e == "bgm_event")
        );

        // Live world BGM is still included when stopping one client, without clearing global state.
        let stopped = playback.take_client_tracks(3, Some(1));
        assert!(stopped.iter().any(|(s, e)| *s == 1 && e == "bgm_event"));
        assert!(playback.tracks.world.contains("bgm_event"));

        // Stopping interruptible tracks also prunes them from per_client for other clients.
        playback.tracks.record_client(4, 1, "bgm_event");
        let cleared = playback.take_interruptible();
        assert!(cleared.contains("bgm_event"));
        assert!(!playback.tracks.per_client.contains_key(&4));
    }
}
