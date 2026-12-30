//! Modifier-only dictation shortcuts on X11, such as the default Right Alt.
//!
//! `XGrabKey` cannot serve these: grabbing a modifier takes the whole keyboard
//! while it is held, so AltGr characters and every Alt+key shortcut would stop
//! working. XInput2 raw events report the key without taking it from anyone.
//! Only the dictation key itself is ever acted on; other key codes are used to
//! tell "tapped alone" from "part of a combination" and are never stored.

use std::collections::{HashMap, HashSet};

use x11rb::{
    connection::Connection,
    protocol::{
        xinput::{self, ConnectionExt as _, KeyEventFlags, XIEventMask},
        xproto::ConnectionExt as _,
        Event,
    },
    rust_connection::RustConnection,
};

use openless_core::HotkeyRuntimeTarget;

const ALT_R: u32 = 0xffea;
/// What Right Alt produces on layouts with an AltGr level (German, French, ...).
const LEVEL3_SHIFT: u32 = 0xfe03;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Edge {
    Pressed(u64),
    Combined(u64),
    Released(u64),
}

#[derive(Default)]
struct Tracker {
    trigger: HashSet<u8>,
    modifiers: HashSet<u8>,
    down: HashSet<u8>,
    held: Option<(u8, u64)>,
    combined: bool,
}

impl Tracker {
    fn press(&mut self, key: u8, blocked: bool, next_id: impl FnOnce() -> u64) -> Option<Edge> {
        let modifier = self.modifiers.contains(&key);
        let alone = self.down.is_empty();
        if modifier && !self.down.insert(key) {
            return None;
        }
        if let Some((_, id)) = self.held {
            return (!modifier && !std::mem::replace(&mut self.combined, true))
                .then_some(Edge::Combined(id));
        }
        if blocked || !alone || !self.trigger.contains(&key) {
            return None;
        }
        let id = next_id();
        self.held = Some((key, id));
        self.combined = false;
        Some(Edge::Pressed(id))
    }

    fn release(&mut self, key: u8) -> Option<Edge> {
        self.down.remove(&key);
        self.held
            .take_if(|(held, _)| *held == key)
            .map(|(_, id)| Edge::Released(id))
    }

    fn reset(&mut self) -> Option<Edge> {
        self.down.clear();
        self.held.take().map(|(_, id)| Edge::Released(id))
    }
}

fn is_modifier(symbol: u32) -> bool {
    matches!(symbol, 0xffe1..=0xffee | LEVEL3_SHIFT | 0xff7e)
}

fn trigger_symbol(target: &HotkeyRuntimeTarget) -> Option<u32> {
    let binding = &target.dictation;
    if !crate::settings::is_bare_modifier_binding(binding) {
        return None;
    }
    crate::shortcut_to_raw(binding)
        .ok()
        .map(|(symbol, _)| symbol)
        .filter(|symbol| is_modifier(*symbol))
}

fn trigger_keys(keys: &HashMap<u8, Vec<u32>>, symbol: u32) -> HashSet<u8> {
    let with = |wanted: u32| -> HashSet<u8> {
        keys.iter()
            .filter(|(_, symbols)| symbols.first() == Some(&wanted))
            .map(|(key, _)| *key)
            .collect()
    };
    let found = with(symbol);
    if found.is_empty() && symbol == ALT_R {
        return with(LEVEL3_SHIFT);
    }
    found
}

pub(crate) struct ModifierWatch {
    connection: RustConnection,
    symbol: u32,
    tracker: Tracker,
}

impl ModifierWatch {
    /// `None` when the dictation shortcut is not a lone modifier or XInput2 is missing.
    pub(crate) fn start(target: &HotkeyRuntimeTarget) -> Option<Self> {
        let symbol = trigger_symbol(target)?;
        let (connection, screen) = x11rb::connect(None).ok()?;
        let root = connection.setup().roots.get(screen)?.root;
        let version = connection.xinput_xi_query_version(2, 2).ok()?.reply().ok()?;
        if version.major_version < 2 {
            return None;
        }
        connection
            .xinput_xi_select_events(
                root,
                &[xinput::EventMask {
                    deviceid: xinput::Device::ALL_MASTER.into(),
                    mask: vec![XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_KEY_RELEASE],
                }],
            )
            .ok()?
            .check()
            .ok()?;
        let mut watch = Self {
            connection,
            symbol,
            tracker: Tracker::default(),
        };
        watch.read_keymap()?;
        if watch.tracker.trigger.is_empty() {
            return None;
        }
        Some(watch)
    }

    fn read_keymap(&mut self) -> Option<()> {
        let setup = self.connection.setup();
        let (first, last) = (setup.min_keycode, setup.max_keycode);
        let map = self
            .connection
            .get_keyboard_mapping(first, last - first + 1)
            .ok()?
            .reply()
            .ok()?;
        let width = usize::from(map.keysyms_per_keycode).max(1);
        let keys: HashMap<u8, Vec<u32>> = (first..=last)
            .zip(map.keysyms.chunks(width))
            .map(|(key, symbols)| (key, symbols.to_vec()))
            .collect();
        self.tracker.trigger = trigger_keys(&keys, self.symbol);
        self.tracker.modifiers = keys
            .iter()
            .filter(|(_, symbols)| symbols.first().is_some_and(|symbol| is_modifier(*symbol)))
            .map(|(key, _)| *key)
            .collect();
        Some(())
    }

    pub(crate) fn symbol(&self) -> u32 {
        self.symbol
    }

    /// Edges since the last call. `Err` means the connection is gone.
    pub(crate) fn poll(&mut self) -> Result<Vec<Edge>, Vec<Edge>> {
        let mut edges = Vec::new();
        loop {
            let event = match self.connection.poll_for_event() {
                Ok(Some(event)) => event,
                Ok(None) => return Ok(edges),
                Err(_) => {
                    edges.extend(self.tracker.reset());
                    return Err(edges);
                }
            };
            edges.extend(match event {
                Event::XinputRawKeyPress(key)
                    if !key.flags.contains(KeyEventFlags::KEY_REPEAT) =>
                {
                    self.tracker.press(
                        key.detail as u8,
                        crate::session_lifecycle::capture_blocked(),
                        crate::hotkeys::next_press_id,
                    )
                }
                Event::XinputRawKeyRelease(key) => self.tracker.release(key.detail as u8),
                Event::MappingNotify(_) => {
                    let released = self.tracker.reset();
                    let _ = self.read_keymap();
                    released
                }
                _ => None,
            });
        }
    }

    pub(crate) fn finish(mut self) -> Option<Edge> {
        self.tracker.reset()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CTRL: u8 = 37;
    const RIGHT_ALT: u8 = 108;
    const LETTER: u8 = 38;

    fn tracker() -> Tracker {
        Tracker {
            trigger: HashSet::from([RIGHT_ALT]),
            modifiers: HashSet::from([CTRL, RIGHT_ALT]),
            ..Tracker::default()
        }
    }

    #[test]
    fn lone_modifier_reports_one_press_and_its_release() {
        let mut keys = tracker();
        assert_eq!(keys.press(RIGHT_ALT, false, || 7), Some(Edge::Pressed(7)));
        assert_eq!(keys.press(RIGHT_ALT, false, || 8), None);
        assert_eq!(keys.release(RIGHT_ALT), Some(Edge::Released(7)));
        assert_eq!(keys.release(RIGHT_ALT), None);
    }

    #[test]
    fn alt_plus_letter_is_a_combination_once() {
        let mut keys = tracker();
        keys.press(RIGHT_ALT, false, || 1);
        assert_eq!(keys.press(LETTER, false, || 2), Some(Edge::Combined(1)));
        assert_eq!(keys.press(LETTER, false, || 3), None);
        assert_eq!(keys.release(LETTER), None);
        assert_eq!(keys.release(RIGHT_ALT), Some(Edge::Released(1)));
    }

    #[test]
    fn other_keys_and_ctrl_alt_never_start_dictation() {
        let mut keys = tracker();
        assert_eq!(keys.press(LETTER, false, || 1), None);
        keys.release(LETTER);
        assert_eq!(keys.press(CTRL, false, || 2), None);
        assert_eq!(keys.press(RIGHT_ALT, false, || 3), None);
        assert_eq!(keys.release(RIGHT_ALT), None);
        keys.release(CTRL);
        assert_eq!(keys.press(RIGHT_ALT, false, || 4), Some(Edge::Pressed(4)));
    }

    #[test]
    fn a_locked_session_ignores_the_press_but_still_releases() {
        let mut keys = tracker();
        assert_eq!(keys.press(RIGHT_ALT, true, || 1), None);
        assert_eq!(keys.release(RIGHT_ALT), None);
        keys.press(RIGHT_ALT, false, || 2);
        assert_eq!(keys.reset(), Some(Edge::Released(2)));
    }

    #[test]
    fn right_alt_is_found_on_altgr_layouts() {
        let us = HashMap::from([(64, vec![0xffe9]), (108, vec![ALT_R])]);
        let german = HashMap::from([(64, vec![0xffe9]), (108, vec![LEVEL3_SHIFT])]);
        assert_eq!(trigger_keys(&us, ALT_R), HashSet::from([108]));
        assert_eq!(trigger_keys(&german, ALT_R), HashSet::from([108]));
        assert!(trigger_keys(&german, 0xffec).is_empty());
    }

    #[test]
    fn only_a_lone_modifier_is_watched() {
        let target = |primary: &str, modifiers: &[&str]| {
            let preferences = openless_core::UserPreferences {
                dictation_hotkey: openless_core::shared_types::ShortcutBinding {
                    primary: primary.into(),
                    modifiers: modifiers.iter().map(|tag| tag.to_string()).collect(),
                },
                ..Default::default()
            };
            HotkeyRuntimeTarget::from_preferences(
                &preferences,
                &crate::default_linux_platform_profile(),
            )
        };
        assert_eq!(trigger_symbol(&target("RightAlt", &[])), Some(ALT_R));
        assert_eq!(trigger_symbol(&target("LeftControl", &[])), Some(0xffe3));
        assert_eq!(trigger_symbol(&target("Space", &["ctrl", "alt"])), None);
        assert_eq!(trigger_symbol(&target("MediaPlayPause", &[])), None);
    }
}
