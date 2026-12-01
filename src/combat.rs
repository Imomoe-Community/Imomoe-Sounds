// Copyright (C) 2026 Mai Ooizumi
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::{BTreeMap, HashMap};

use crate::Actor;

#[derive(Default)]
pub(crate) struct Combat {
    first_blood: bool,
    streak: HashMap<i32, usize>,
    headshot_kills: HashMap<i32, usize>,
    combo: HashMap<i32, (usize, f64)>,
    pending: BTreeMap<(Actor, i32), Vec<String>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Death {
    Enemy {
        killer: Actor,
        weapon: String,
        headshot: bool,
    },
    Teamkill {
        killer: Actor,
    },
    World,
    Suicide,
}

pub(crate) fn classify(
    victim: i32,
    attacker: Option<Actor>,
    same_team: bool,
    free_for_all: bool,
    weapon: &str,
    headshot: bool,
) -> Death {
    match attacker {
        None if weapon == "planted_c4" => Death::World,
        None => Death::Suicide,
        Some(killer) if killer.slot == victim => Death::Suicide,
        Some(killer) if same_team && !free_for_all => Death::Teamkill { killer },
        Some(killer) => Death::Enemy {
            killer,
            weapon: weapon.strip_prefix("weapon_").unwrap_or(weapon).into(),
            headshot,
        },
    }
}

impl Combat {
    pub fn new_round(&mut self) {
        self.first_blood = false;
        self.headshot_kills.clear();
        self.combo.clear();
        self.pending.clear();
        // Streak is per life, not per team or half.
    }

    pub fn disconnect(&mut self, actor: Actor) -> Option<i32> {
        self.streak.remove(&actor.slot);
        self.headshot_kills.remove(&actor.slot);
        self.combo.remove(&actor.slot);
        self.pending
            .range((actor, i32::MIN)..=(actor, i32::MAX))
            .next_back()
            .map(|((_, tick), _)| *tick)
    }

    // Attacker cues settle together next frame. Only suicide plays immediately.
    pub fn death(
        &mut self,
        victim: i32,
        death: Death,
        tick: i32,
        game_time: f64,
        combo_window: f64,
        shutdown_min: usize,
    ) -> Option<&'static str> {
        let previous = self.streak.remove(&victim).unwrap_or_default();
        self.headshot_kills.remove(&victim);
        self.combo.remove(&victim);
        match death {
            Death::World => {}
            Death::Suicide => return Some("suicide"),
            Death::Teamkill { killer } => {
                self.pending
                    .entry((killer, tick))
                    .or_default()
                    .push("teamkill".into());
            }
            Death::Enemy {
                killer,
                weapon,
                headshot,
            } => {
                let streak = self.streak.entry(killer.slot).or_default();
                *streak += 1;
                let streak = *streak;
                let combo_count = if combo_window > 0.0 && game_time.is_finite() {
                    let entry = self.combo.entry(killer.slot).or_insert((0, game_time));
                    if entry.0 > 0 && game_time >= entry.1 && (game_time - entry.1) <= combo_window
                    {
                        entry.0 += 1;
                    } else {
                        entry.0 = 1;
                    }
                    entry.1 = game_time;
                    entry.0
                } else {
                    0
                };
                let first = !std::mem::replace(&mut self.first_blood, true);
                let cues = self.pending.entry((killer, tick)).or_default();
                if first {
                    cues.push("first_blood".into());
                }
                if combo_count >= 2 {
                    cues.push(format!("combo.{combo_count}"));
                }
                cues.push(format!("streak.{streak}"));
                if previous >= shutdown_min {
                    cues.push("streak_shutdown".into());
                }
                if !weapon.is_empty() {
                    cues.push(format!("weapons.{weapon}"));
                }
                if headshot {
                    let count = self.headshot_kills.entry(killer.slot).or_default();
                    *count += 1;
                    cues.push(format!("headshot_streak.{count}"));
                    cues.push("headshot".into());
                }
                cues.push("kill".into());
            }
        }
        None
    }

    pub fn take_pending_before(&mut self, tick: i32) -> Vec<(Actor, Vec<String>)> {
        self.pending
            .extract_if(.., |&(_, pending_tick), _| pending_tick < tick)
            .map(|((actor, _), mut cues)| {
                cues.sort_by_key(|cue| cue_priority(cue));
                cues.dedup();
                (actor, cues)
            })
            .collect()
    }
}

#[derive(PartialEq, Eq)]
pub(crate) enum Dimension<'a> {
    FirstBlood,
    Combo,
    Streak,
    StreakShutdown,
    Weapon(&'a str),
    Headshot,
    Kill,
    Teamkill,
    Other(&'a str),
}

pub(crate) fn cue_dimension(cue: &str) -> Dimension<'_> {
    if cue == "first_blood" {
        Dimension::FirstBlood
    } else if cue.starts_with("combo.") {
        Dimension::Combo
    } else if cue.starts_with("streak.") {
        Dimension::Streak
    } else if cue == "streak_shutdown" {
        Dimension::StreakShutdown
    } else if let Some(weapon) = cue.strip_prefix("weapons.") {
        Dimension::Weapon(weapon)
    } else if cue.starts_with("headshot_streak.") || cue == "headshot" {
        Dimension::Headshot
    } else if cue == "kill" {
        Dimension::Kill
    } else if cue == "teamkill" {
        Dimension::Teamkill
    } else {
        Dimension::Other(cue)
    }
}

fn cue_priority(cue: &str) -> (u8, usize) {
    if cue == "first_blood" {
        (0, 0)
    } else if let Some(combo) = cue
        .strip_prefix("combo.")
        .and_then(|n| n.parse::<usize>().ok())
    {
        (1, usize::MAX - combo)
    } else if let Some(streak) = cue
        .strip_prefix("streak.")
        .and_then(|n| n.parse::<usize>().ok())
    {
        (2, usize::MAX - streak)
    } else if cue == "streak_shutdown" {
        (3, 0)
    } else if cue.starts_with("weapons.") {
        (4, 0)
    } else if let Some(hs) = cue
        .strip_prefix("headshot_streak.")
        .and_then(|n| n.parse::<usize>().ok())
    {
        (5, usize::MAX - hs)
    } else if cue == "headshot" {
        (6, 0)
    } else if cue == "kill" {
        (7, 0)
    } else if cue == "teamkill" {
        (9, 0)
    } else {
        (8, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn actor(slot: i32) -> Actor {
        Actor {
            slot,
            generation: 0,
        }
    }

    fn enemy(killer: i32, weapon: &str, headshot: bool) -> Death {
        Death::Enemy {
            killer: actor(killer),
            weapon: weapon.into(),
            headshot,
        }
    }

    fn settle(c: &mut Combat, tick: i32, actor: i32) -> Vec<String> {
        let [(slot, cues)] = c.take_pending_before(tick).try_into().unwrap();
        assert_eq!(slot.slot, actor);
        cues
    }

    #[test]
    fn same_tick_multikill_counts_and_death_enables_shutdown() {
        let mut c = Combat::default();
        c.death(2, enemy(1, "hegrenade", false), 41, 10.0, 2.0, 3);
        c.death(3, enemy(1, "hegrenade", false), 41, 10.0, 2.0, 3);
        assert!(c.take_pending_before(41).is_empty());
        assert_eq!(
            settle(&mut c, 42, 1),
            [
                "first_blood",
                "combo.2",
                "streak.2",
                "streak.1",
                "weapons.hegrenade",
                "kill"
            ]
        );
        c.death(4, enemy(1, "new_weapon", true), 42, 10.5, 2.0, 3);
        assert_eq!(
            settle(&mut c, 43, 1),
            [
                "combo.3",
                "streak.3",
                "weapons.new_weapon",
                "headshot_streak.1",
                "headshot",
                "kill"
            ]
        );
        c.new_round(); // A team-side change cannot erase the per-life streak.
        c.death(1, enemy(5, "ak47", false), 43, 15.0, 2.0, 3);
        assert_eq!(
            settle(&mut c, 44, 5),
            [
                "first_blood",
                "streak.1",
                "streak_shutdown",
                "weapons.ak47",
                "kill"
            ]
        );
        c.death(6, enemy(1, "ak47", false), 44, 15.5, 2.0, 3);
        assert_eq!(settle(&mut c, 45, 1)[0], "streak.1");
    }

    #[test]
    fn ffa_and_self_or_world_death_are_classified_without_eating_first_blood() {
        assert_eq!(
            classify(1, None, false, true, "planted_c4", false),
            Death::World
        );
        assert_eq!(
            classify(1, None, false, true, "world", false),
            Death::Suicide
        );
        assert_eq!(
            classify(1, Some(actor(1)), true, true, "hegrenade", false),
            Death::Suicide
        );
        let mut c = Combat::default();
        let tk = classify(1, Some(actor(2)), true, false, "ak47", false);
        c.death(1, tk, 0, 1.0, 2.0, 3);
        assert_eq!(settle(&mut c, 1, 2), ["teamkill"]);
        assert_eq!(c.death(1, Death::Suicide, 1, 2.0, 2.0, 3), Some("suicide"));
        let ffa = classify(1, Some(actor(2)), true, true, "weapon_ak47", false);
        c.death(1, ffa, 2, 3.0, 2.0, 3);
        assert_eq!(
            settle(&mut c, 3, 2),
            ["first_blood", "streak.1", "weapons.ak47", "kill"]
        );
    }

    #[test]
    fn same_tick_teamkill_is_lowest_priority_and_does_not_consume_first_blood() {
        let mut c = Combat::default();
        c.death(2, Death::Teamkill { killer: actor(1) }, 41, 10.0, 2.0, 3);
        c.death(3, enemy(1, "hegrenade", false), 41, 10.0, 2.0, 3);
        assert_eq!(
            settle(&mut c, 42, 1),
            [
                "first_blood",
                "streak.1",
                "weapons.hegrenade",
                "kill",
                "teamkill"
            ]
        );
    }

    #[test]
    fn uncredited_world_death_does_not_play_suicide_or_consume_first_blood() {
        let mut c = Combat::default();
        assert_eq!(
            c.death(
                2,
                classify(2, None, false, false, "planted_c4", false),
                1,
                1.0,
                2.0,
                3
            ),
            None
        );
        assert!(c.take_pending_before(2).is_empty());
        c.death(3, enemy(1, "ak47", false), 2, 2.0, 2.0, 3);
        assert_eq!(settle(&mut c, 3, 1)[0], "first_blood");
    }

    #[test]
    fn combo_uses_a_time_window_but_headshots_count_per_life_and_round() {
        let mut c = Combat::default();
        c.death(2, enemy(1, "ak47", true), 10, 10.0, 2.0, 3);
        let k1 = settle(&mut c, 11, 1);
        assert!(k1.contains(&"headshot_streak.1".into()));
        assert!(!k1.iter().any(|x| x.starts_with("combo.")));

        // A bodyshot within the window advances only the combo.
        c.death(3, enemy(1, "ak47", false), 11, 11.5, 2.0, 3);
        let k2 = settle(&mut c, 12, 1);
        assert!(k2.contains(&"combo.2".into()));
        assert!(!k2.iter().any(|x| x.starts_with("headshot")));

        // The combo expired, but this is still the attacker's second headshot kill.
        c.death(4, enemy(1, "ak47", true), 12, 14.0, 2.0, 3);
        let k3 = settle(&mut c, 13, 1);
        assert!(!k3.iter().any(|x| x.starts_with("combo.")));
        assert!(k3.contains(&"headshot_streak.2".into()));

        // The new round resets headshots and combo, but not the per-life kill streak.
        c.new_round();
        c.death(5, enemy(1, "ak47", true), 13, 14.5, 2.0, 3);
        let k4 = settle(&mut c, 14, 1);
        assert!(k4.contains(&"first_blood".into()));
        assert!(k4.contains(&"streak.4".into()));
        assert!(k4.contains(&"headshot_streak.1".into()));
        assert!(!k4.iter().any(|x| x.starts_with("combo.")));

        c.death(1, Death::World, 14, 15.0, 2.0, 3);
        c.death(6, enemy(1, "ak47", true), 15, 16.0, 2.0, 3);
        assert!(settle(&mut c, 16, 1).contains(&"headshot_streak.1".into()));
    }
}
