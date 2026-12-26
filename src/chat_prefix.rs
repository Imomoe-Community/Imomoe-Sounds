// Copyright (C) 2026 Mai Ooizumi
// SPDX-License-Identifier: AGPL-3.0-or-later

use plugify::Str;

type GetChatPrefix = unsafe extern "C" fn(&mut Str) -> bool;

#[allow(non_upper_case_globals)]
#[unsafe(no_mangle)]
static mut __imomoe_chat_prefix_GetChatPrefix: Option<GetChatPrefix> = None;

fn provider_loaded() -> bool {
    #[cfg(test)]
    {
        true
    }
    #[cfg(not(test))]
    {
        plugify::is_loaded(
            plugify::StrView::new("imomoe_chat_prefix"),
            plugify::StrView::new(">=0.1.0"),
        )
    }
}

pub(super) fn draw() -> Option<String> {
    if !provider_loaded() {
        return None;
    }
    let get = unsafe { std::ptr::addr_of!(__imomoe_chat_prefix_GetChatPrefix).read() }?;
    let mut prefix = Str::new();
    if !unsafe { get(&mut prefix) } {
        return None;
    }
    for_colored_chat(prefix.as_str())
}

fn for_colored_chat(wire: &str) -> Option<String> {
    let prefix = wire.strip_prefix(' ')?;
    if wire.len() > 96
        || !prefix.ends_with("\x01 ")
        || !prefix
            .chars()
            .all(|ch| !ch.is_control() || ('\x01'..='\x10').contains(&ch))
        || !prefix
            .chars()
            .any(|ch| !ch.is_whitespace() && !ch.is_control())
    {
        return None;
    }
    // S2SDK supplies the leading space and would turn a literal blue-grey byte into a newline.
    Some(prefix.replace('\x0A', "{bluegrey}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{s2sdk, tests::with_player_test_state, toggle_sound, with_state};
    use s2sdk::ConCommandContext::{self, Chat, Console};
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn player_toggle_draws_one_shared_prefix_only_for_opted_in_chat() {
        static DRAWS: AtomicUsize = AtomicUsize::new(0);
        static REPLIES: Mutex<Vec<(i32, ConCommandContext, String)>> = Mutex::new(Vec::new());
        unsafe extern "C" fn language(slot: i32) -> Str {
            Str::from_str(if slot == 0 { "zh-CN" } else { "en" })
        }
        unsafe extern "C" fn get(out: &mut Str) -> bool {
            DRAWS.fetch_add(1, Ordering::Relaxed);
            *out = Str::from_str(" \x0A[Community]\x01 ");
            true
        }
        unsafe extern "C" fn reply(context: ConCommandContext, slot: i32, text: &Str) {
            REPLIES
                .lock()
                .unwrap()
                .push((slot, context, text.as_str().into()));
        }
        with_player_test_state(r#"{"chat_prefix_marker":"[brand]"}"#, || {
            unsafe {
                s2sdk::__s2sdk_GetClientLanguageCode = Some(language);
                s2sdk::__s2sdk_ReplyToCommand = Some(reply);
            }
            assert_eq!(toggle_sound(-1, Console), s2sdk::ResultType::Continue);
            toggle_sound(0, Chat); // Provider absent.
            unsafe { __imomoe_chat_prefix_GetChatPrefix = Some(get) };
            toggle_sound(0, Chat);
            toggle_sound(1, Console);

            with_state(|state| state.playback.config = crate::Config::parse("{}").unwrap().into());
            toggle_sound(1, Chat); // Provider present but no marker configured.
            assert_eq!(DRAWS.load(Ordering::Relaxed), 1);
            assert_eq!(
                *REPLIES.lock().unwrap(),
                [
                    (0, Chat, "已关闭播报音效".into()),
                    (0, Chat, "{bluegrey}[Community]\x01 已开启播报音效".into()),
                    (1, Console, "Announcements muted.".into()),
                    (1, Chat, "Announcements enabled.".into()),
                ]
            );
            unsafe {
                __imomoe_chat_prefix_GetChatPrefix = None;
                s2sdk::__s2sdk_GetClientLanguageCode = None;
                s2sdk::__s2sdk_ReplyToCommand = None;
            }
        });
    }

    #[test]
    fn malformed_external_prefix_is_omitted() {
        for invalid in ["", " \x01 ", "[missing padding]", " valid\x11\x01 "] {
            assert!(for_colored_chat(invalid).is_none());
        }
        assert!(for_colored_chat(&format!(" {}\x01 ", "x".repeat(96))).is_none());
    }
}
