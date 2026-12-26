use crate::input::{InputGlobals, discover_input_globals, sleep_cancellable, wayland_timestamp_ms};
use anyhow::{Context, Result, anyhow};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{MemfdFlags, memfd_create};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{ErrorKind, Write as _};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use wayland_client::backend::WaylandError;
use wayland_client::protocol::wl_keyboard;
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};

const KEYMAP_FORMAT_XKB_V1: u32 = 1;
const SOCKET_WRITABLE_TIMEOUT_SECONDS: i64 = 5;

const FIRST_XKB_KEYCODE: u32 = 8;
const LAST_XKB_KEYCODE: u32 = 255;
const MAX_EVDEV_CODE: u32 = LAST_XKB_KEYCODE - FIRST_XKB_KEYCODE; // 247

/// Settle delay before evicting/reassigning dynamic Unicode evdev slots so the
/// focused client processes previous key events under the prior keymap first.
const KEYMAP_REASSIGN_SETTLE: Duration = Duration::from_millis(50);

// Linux evdev codes for right-side modifiers; kept free from dynamic allocation.
const RESERVED_EXTRA_EVDEV_CODES: [u32; 5] = [0, 54, 97, 100, 126];

const EVDEV_LEFT_CTRL: u32 = 29;
const EVDEV_LEFT_SHIFT: u32 = 42;
const EVDEV_LEFT_ALT: u32 = 56;
const EVDEV_CAPS_LOCK: u32 = 58;
const EVDEV_LEFT_SUPER: u32 = 125;
pub const MAX_HOLD_KEYS: usize = 8;
const TARGET_CHECK_INTERVAL: Duration = Duration::from_millis(50);

const FUNCTION_KEYSYMS: [&str; 24] = [
    "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12", "F13", "F14", "F15",
    "F16", "F17", "F18", "F19", "F20", "F21", "F22", "F23", "F24",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Modifier {
    Shift,
    Control,
    Alt,
    Super,
}

impl Modifier {
    pub fn mask(self) -> u32 {
        match self {
            Modifier::Shift => 1 << 0,
            Modifier::Control => 1 << 2,
            Modifier::Alt => 1 << 3,
            Modifier::Super => 1 << 6,
        }
    }

    pub fn evdev_code(self) -> u32 {
        match self {
            Modifier::Shift => EVDEV_LEFT_SHIFT,
            Modifier::Control => EVDEV_LEFT_CTRL,
            Modifier::Alt => EVDEV_LEFT_ALT,
            Modifier::Super => EVDEV_LEFT_SUPER,
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => Some(Modifier::Control),
            "shift" => Some(Modifier::Shift),
            "alt" => Some(Modifier::Alt),
            "super" | "meta" | "win" | "logo" | "command" => Some(Modifier::Super),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum KeyId {
    Named(&'static str),
    Letter(char),
    Character(char),
}

fn shifted_us_symbol(character: char) -> Option<char> {
    const PAIRS: &[(char, char)] = &[
        ('1', '!'),
        ('2', '@'),
        ('3', '#'),
        ('4', '$'),
        ('5', '%'),
        ('6', '^'),
        ('7', '&'),
        ('8', '*'),
        ('9', '('),
        ('0', ')'),
        ('-', '_'),
        ('=', '+'),
        ('[', '{'),
        (']', '}'),
        (';', ':'),
        ('\'', '"'),
        ('`', '~'),
        ('\\', '|'),
        (',', '<'),
        ('.', '>'),
        ('/', '?'),
    ];
    PAIRS
        .iter()
        .find_map(|&(lo, hi)| (lo == character).then_some(hi))
}

impl KeyId {
    fn xkb_type(&self) -> &'static str {
        match self {
            KeyId::Letter(_) => "ALPHABETIC",
            KeyId::Character(ch) if shifted_us_symbol(*ch).is_some() => "TWO_LEVEL",
            _ => "ONE_LEVEL",
        }
    }

    fn keysym_names(&self) -> Vec<String> {
        match self {
            KeyId::Named(keysym) => vec![(*keysym).to_owned()],
            KeyId::Character(character) => match shifted_us_symbol(*character) {
                Some(shifted) => vec![
                    keysym_name_for_character(*character),
                    keysym_name_for_character(shifted),
                ],
                None => vec![keysym_name_for_character(*character)],
            },
            KeyId::Letter(lowercase) => {
                let uppercase = lowercase.to_uppercase().next().unwrap_or(*lowercase);
                vec![
                    keysym_name_for_character(*lowercase),
                    keysym_name_for_character(uppercase),
                ]
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Chord {
    pub modifiers: Vec<Modifier>,
    pub key: KeyId,
}

#[derive(Clone)]
pub struct Keymap {
    text: String,
    evdev_codes: HashMap<KeyId, u32>,
    dynamic_keys: Vec<KeyId>,
}

fn standard_base_entries() -> Vec<(KeyId, u32)> {
    const NAMED: &[(&str, u32)] = &[
        ("Control_L", EVDEV_LEFT_CTRL),
        ("Shift_L", EVDEV_LEFT_SHIFT),
        ("Alt_L", EVDEV_LEFT_ALT),
        ("Super_L", EVDEV_LEFT_SUPER),
        ("Escape", 1),
        ("BackSpace", 14),
        ("Tab", 15),
        ("Return", 28),
        ("space", 57),
        ("Caps_Lock", EVDEV_CAPS_LOCK),
        ("Print", 99),
        ("Home", 102),
        ("Up", 103),
        ("Prior", 104),
        ("Left", 105),
        ("Right", 106),
        ("End", 107),
        ("Down", 108),
        ("Next", 109),
        ("Insert", 110),
        ("Delete", 111),
        ("Pause", 119),
    ];
    const FN_CODES: [u32; 24] = [
        59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 87, 88, 183, 184, 185, 186, 187, 188, 189, 190,
        191, 192, 193, 194,
    ];
    const CHARS: &[(char, u32)] = &[
        ('1', 2),
        ('2', 3),
        ('3', 4),
        ('4', 5),
        ('5', 6),
        ('6', 7),
        ('7', 8),
        ('8', 9),
        ('9', 10),
        ('0', 11),
        ('-', 12),
        ('=', 13),
        ('[', 26),
        (']', 27),
        (';', 39),
        ('\'', 40),
        ('`', 41),
        ('\\', 43),
        (',', 51),
        ('.', 52),
        ('/', 53),
    ];
    const LETTERS: &[(char, u32)] = &[
        ('q', 16),
        ('w', 17),
        ('e', 18),
        ('r', 19),
        ('t', 20),
        ('y', 21),
        ('u', 22),
        ('i', 23),
        ('o', 24),
        ('p', 25),
        ('a', 30),
        ('s', 31),
        ('d', 32),
        ('f', 33),
        ('g', 34),
        ('h', 35),
        ('j', 36),
        ('k', 37),
        ('l', 38),
        ('z', 44),
        ('x', 45),
        ('c', 46),
        ('v', 47),
        ('b', 48),
        ('n', 49),
        ('m', 50),
    ];
    NAMED
        .iter()
        .map(|&(k, c)| (KeyId::Named(k), c))
        .chain(
            FUNCTION_KEYSYMS
                .iter()
                .zip(FN_CODES)
                .map(|(&k, c)| (KeyId::Named(k), c)),
        )
        .chain(CHARS.iter().map(|&(k, c)| (KeyId::Character(k), c)))
        .chain(LETTERS.iter().map(|&(k, c)| (KeyId::Letter(k), c)))
        .collect()
}

fn dynamic_evdev_pool() -> Vec<u32> {
    let mut reserved: HashSet<u32> = RESERVED_EXTRA_EVDEV_CODES.into_iter().collect();
    for (_, code) in standard_base_entries() {
        reserved.insert(code);
    }
    (1..=MAX_EVDEV_CODE)
        .filter(|code| !reserved.contains(code))
        .collect()
}

pub fn combined_modifier_mask(modifiers: &[Modifier]) -> u32 {
    modifiers
        .iter()
        .fold(0, |mask, modifier| mask | modifier.mask())
}

fn single_character(name: &str) -> Option<char> {
    let mut characters = name.chars();
    let first = characters.next()?;
    characters.next().is_none().then_some(first)
}

fn lowercase_and_uppercase(character: char) -> Option<(char, char)> {
    let mut lowercase = character.to_lowercase();
    let mut uppercase = character.to_uppercase();
    let (lower, upper) = (lowercase.next()?, uppercase.next()?);
    let each_is_one_character = lowercase.next().is_none() && uppercase.next().is_none();
    (each_is_one_character && lower != upper).then_some((lower, upper))
}

fn key_for_character(character: char) -> KeyId {
    match lowercase_and_uppercase(character) {
        Some((lowercase, _)) => KeyId::Letter(lowercase),
        None => KeyId::Character(character),
    }
}

fn named_key(name: &str) -> Option<KeyId> {
    let lowercase = name.to_ascii_lowercase();
    let function_number = lowercase
        .strip_prefix('f')
        .and_then(|digits| digits.parse::<usize>().ok())
        .filter(|number| (1..=FUNCTION_KEYSYMS.len()).contains(number));
    if let Some(number) = function_number {
        return Some(KeyId::Named(FUNCTION_KEYSYMS[number - 1]));
    }
    let keysym = match lowercase.as_str() {
        "enter" | "return" => "Return",
        "esc" | "escape" => "Escape",
        "tab" => "Tab",
        "space" => "space",
        "backspace" => "BackSpace",
        "delete" | "del" => "Delete",
        "home" => "Home",
        "end" => "End",
        "pageup" | "page_up" => "Prior",
        "pagedown" | "page_down" => "Next",
        "left" | "leftarrow" => "Left",
        "right" | "rightarrow" => "Right",
        "up" | "uparrow" => "Up",
        "down" | "downarrow" => "Down",
        "capslock" => "Caps_Lock",
        "insert" => "Insert",
        "printscreen" => "Print",
        "pause" => "Pause",
        _ => {
            let punctuation = match lowercase.as_str() {
                "plus" => '+',
                "minus" => '-',
                "equal" | "equals" => '=',
                "underscore" => '_',
                "bracketleft" => '[',
                "bracketright" => ']',
                "braceleft" => '{',
                "braceright" => '}',
                "slash" => '/',
                "question" => '?',
                "backslash" => '\\',
                "bar" => '|',
                "comma" => ',',
                "less" => '<',
                "period" => '.',
                "greater" => '>',
                "semicolon" => ';',
                "colon" => ':',
                "apostrophe" | "quote" => '\'',
                "quotedbl" => '"',
                "grave" | "backtick" => '`',
                "asciitilde" | "tilde" => '~',
                "exclam" => '!',
                "at" => '@',
                "numbersign" => '#',
                "dollar" => '$',
                "percent" => '%',
                "asciicircum" => '^',
                "ampersand" => '&',
                "asterisk" => '*',
                "parenleft" => '(',
                "parenright" => ')',
                _ => return None,
            };
            return Some(KeyId::Character(punctuation));
        }
    };
    Some(KeyId::Named(keysym))
}

fn split_chord_tokens(chord: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut rest = chord.trim();
    while !rest.is_empty() {
        if rest == "+" {
            tokens.push("+");
            break;
        }
        if let Some(after_plus) = rest.strip_prefix('+') {
            rest = after_plus.trim_start();
            if rest.is_empty() {
                tokens.push("+");
                break;
            }
            continue;
        }
        match rest.find('+') {
            Some(pos) => {
                let part = rest[..pos].trim();
                if !part.is_empty() {
                    tokens.push(part);
                }
                rest = rest[pos + 1..].trim_start();
                if rest.is_empty() {
                    tokens.push("+");
                    break;
                }
            }
            None => {
                let part = rest.trim();
                if !part.is_empty() {
                    tokens.push(part);
                }
                break;
            }
        }
    }
    tokens
}

fn parse_key(name: &str) -> Result<KeyId> {
    match single_character(name) {
        Some(' ') => Ok(KeyId::Named("space")),
        Some(character) => Ok(key_for_character(character)),
        None => named_key(name).ok_or_else(|| anyhow!("unknown key {name:?} in key chord")),
    }
}

fn is_uppercase_letter(name: &str) -> bool {
    single_character(name)
        .and_then(lowercase_and_uppercase)
        .zip(single_character(name))
        .is_some_and(|((_, upper), typed)| typed == upper)
}

pub fn parse_chord(chord: &str) -> Result<Chord> {
    let mut modifiers = Vec::new();
    let mut key = None;
    let mut shift_implied_by_uppercase = false;
    for part in split_chord_tokens(chord) {
        if let Some(modifier) = Modifier::from_name(part) {
            if !modifiers.contains(&modifier) {
                modifiers.push(modifier);
            }
        } else if key.replace(parse_key(part)?).is_some() {
            return Err(anyhow!(
                "key chord {chord:?} has more than one non-modifier key"
            ));
        } else {
            shift_implied_by_uppercase = is_uppercase_letter(part);
        }
    }
    let key = key.ok_or_else(|| anyhow!("key chord {chord:?} does not contain a key"))?;
    // Bare uppercase letters ("A") imply Shift, whereas modified chords ("Ctrl+N")
    // treat letter case as notation and require an explicit "Shift" modifier.
    if shift_implied_by_uppercase && modifiers.is_empty() {
        modifiers.push(Modifier::Shift);
    }
    Ok(Chord { modifiers, key })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeldKeys {
    pub modifiers: Vec<Modifier>,
    pub keys: Vec<KeyId>,
}

impl HeldKeys {
    pub fn is_empty(&self) -> bool {
        self.modifiers.is_empty() && self.keys.is_empty()
    }
}

pub fn parse_held_keys(
    modifiers: Option<&[String]>,
    hold_keys: Option<&[String]>,
) -> Result<HeldKeys> {
    let mut parsed_modifiers = Vec::new();
    for raw in modifiers.unwrap_or_default() {
        let name = raw.trim();
        let modifier = Modifier::from_name(name).ok_or_else(|| {
            anyhow!("unknown modifier {raw:?}; expected ctrl, shift, alt or super")
        })?;
        if !parsed_modifiers.contains(&modifier) {
            parsed_modifiers.push(modifier);
        }
    }

    let raw_keys = hold_keys.unwrap_or_default();
    if raw_keys.len() > MAX_HOLD_KEYS {
        return Err(anyhow!(
            "hold_keys accepts at most {MAX_HOLD_KEYS} keys, got {}",
            raw_keys.len()
        ));
    }
    let mut parsed_keys = Vec::new();
    for raw in raw_keys {
        let name = raw.trim();
        if name.is_empty() {
            return Err(anyhow!("hold_keys cannot contain an empty key name"));
        }
        if Modifier::from_name(name).is_some() {
            return Err(anyhow!(
                "modifier {raw:?} belongs in modifiers, not hold_keys"
            ));
        }
        let key = parse_key(name)?;
        if !parsed_keys.contains(&key) {
            parsed_keys.push(key);
        }
    }

    Ok(HeldKeys {
        modifiers: parsed_modifiers,
        keys: parsed_keys,
    })
}

fn text_key(character: char) -> Result<Option<KeyId>> {
    match character {
        '\n' => Ok(Some(KeyId::Named("Return"))),
        '\t' => Ok(Some(KeyId::Named("Tab"))),
        '\r' => Ok(None),
        ' ' => Ok(Some(KeyId::Named("space"))),
        control if control.is_control() => Err(anyhow!(
            "cannot type control character U+{:04X}",
            u32::from(control)
        )),
        'a'..='z' => Ok(Some(KeyId::Letter(character))),
        printable => Ok(Some(KeyId::Character(printable))),
    }
}

pub fn keys_for_text(text: &str) -> Result<Vec<KeyId>> {
    let mut keys = Vec::new();
    for character in text.chars() {
        if let Some(key) = text_key(character)? {
            keys.push(key);
        }
    }
    Ok(keys)
}

pub fn split_into_keymap_sized_chunks(text: &str) -> Vec<&str> {
    let capacity = Keymap::character_capacity();
    let base: HashSet<KeyId> = standard_base_entries()
        .into_iter()
        .map(|(key, _)| key)
        .collect();
    let mut chunks = Vec::new();
    let mut distinct_dynamic = HashSet::new();
    let mut chunk_start = 0;
    for (offset, character) in text.char_indices() {
        let needs_dynamic_slot = match text_key(character) {
            Ok(Some(key)) => !base.contains(&key),
            _ => false,
        };
        if needs_dynamic_slot {
            let starts_new_chunk =
                !distinct_dynamic.contains(&character) && distinct_dynamic.len() == capacity;
            if starts_new_chunk {
                chunks.push(&text[chunk_start..offset]);
                chunk_start = offset;
                distinct_dynamic.clear();
            }
            distinct_dynamic.insert(character);
        }
    }
    if chunk_start < text.len() {
        chunks.push(&text[chunk_start..]);
    }
    chunks
}

pub fn keysym_name_for_character(character: char) -> String {
    format!("U{:04X}", u32::from(character))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeymapUpdate {
    Reused,
    ExtendedPreservingSlots,
    ReassignedSlots,
}

impl Keymap {
    pub fn character_capacity() -> usize {
        dynamic_evdev_pool().len()
    }

    pub fn base() -> Self {
        Self::build(&[]).expect("standard base keymap fits within XKB keycode limits")
    }

    pub fn build(extra_keys: &[KeyId]) -> Result<Self> {
        let base_entries = standard_base_entries();
        let pool = dynamic_evdev_pool();
        let mut entries = base_entries;
        let mut evdev_codes: HashMap<KeyId, u32> = entries.iter().cloned().collect();
        let mut dynamic_keys = Vec::new();

        for key in extra_keys {
            if evdev_codes.contains_key(key) {
                continue;
            }
            let Some(&evdev_code) = pool.get(dynamic_keys.len()) else {
                return Err(anyhow!(
                    "{} extra keys do not fit in one keymap (at most {})",
                    dynamic_keys.len() + 1,
                    pool.len()
                ));
            };
            evdev_codes.insert(key.clone(), evdev_code);
            entries.push((key.clone(), evdev_code));
            dynamic_keys.push(key.clone());
        }

        entries.sort_by_key(|(_, code)| *code);
        Ok(Self {
            text: render_keymap(&entries),
            evdev_codes,
            dynamic_keys,
        })
    }

    /// Returns a keymap containing all `needed` keys while keeping every
    /// already-installed key at its exact same evdev code whenever possible.
    fn with_keys(&self, needed: &[KeyId]) -> Result<(Self, KeymapUpdate)> {
        if needed.iter().all(|key| self.evdev_codes.contains_key(key)) {
            return Ok((self.clone(), KeymapUpdate::Reused));
        }

        let mut extended = self.dynamic_keys.clone();
        for key in needed {
            if !self.evdev_codes.contains_key(key) && !extended.contains(key) {
                extended.push(key.clone());
            }
        }
        if extended.len() <= Self::character_capacity() {
            return Ok((
                Self::build(&extended)?,
                KeymapUpdate::ExtendedPreservingSlots,
            ));
        }

        Ok((Self::build(needed)?, KeymapUpdate::ReassignedSlots))
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn evdev_code(&self, key: &KeyId) -> Option<u32> {
        self.evdev_codes.get(key).copied()
    }
}

fn render_keymap(entries: &[(KeyId, u32)]) -> String {
    let mut text = String::from("xkb_keymap {\n");
    let _ = writeln!(text, "xkb_keycodes \"umbriel\" {{");
    let _ = writeln!(text, "minimum = {FIRST_XKB_KEYCODE};");
    let _ = writeln!(text, "maximum = {LAST_XKB_KEYCODE};");
    for (_, evdev_code) in entries {
        let keycode = FIRST_XKB_KEYCODE + evdev_code;
        let _ = writeln!(text, "<K{keycode}> = {keycode};");
    }
    text.push_str("};\n");
    text.push_str(
        "xkb_types \"umbriel\" {\n\
         virtual_modifiers Alt, Super;\n\
         type \"ONE_LEVEL\" {\n\
         modifiers = None;\n\
         map[None] = Level1;\n\
         level_name[Level1] = \"Any\";\n\
         };\n\
         type \"TWO_LEVEL\" {\n\
         modifiers = Shift;\n\
         map[Shift] = Level2;\n\
         level_name[Level1] = \"Base\";\n\
         level_name[Level2] = \"Shift\";\n\
         };\n\
         type \"ALPHABETIC\" {\n\
         modifiers = Shift+Lock;\n\
         map[Shift] = Level2;\n\
         map[Lock] = Level2;\n\
         level_name[Level1] = \"Base\";\n\
         level_name[Level2] = \"Caps\";\n\
         };\n\
         };\n",
    );
    text.push_str(
        "xkb_compat \"umbriel\" {\n\
         virtual_modifiers Alt, Super;\n\
         interpret Shift_L { action = SetMods(modifiers = Shift); };\n\
         interpret Control_L { action = SetMods(modifiers = Control); };\n\
         interpret Alt_L { virtualModifier = Alt; action = SetMods(modifiers = modMapMods); };\n\
         interpret Super_L { virtualModifier = Super; action = SetMods(modifiers = modMapMods); };\n\
         interpret Caps_Lock { action = LockMods(modifiers = Lock); };\n\
         };\n",
    );
    let _ = writeln!(text, "xkb_symbols \"umbriel\" {{");
    for (key, evdev_code) in entries {
        let keycode = FIRST_XKB_KEYCODE + evdev_code;
        let _ = writeln!(
            text,
            "key <K{keycode}> {{ type[Group1] = \"{}\", symbols[Group1] = [ {} ] }};",
            key.xkb_type(),
            key.keysym_names().join(", ")
        );
    }
    let shift_xkb = FIRST_XKB_KEYCODE + EVDEV_LEFT_SHIFT;
    let lock_xkb = FIRST_XKB_KEYCODE + EVDEV_CAPS_LOCK;
    let ctrl_xkb = FIRST_XKB_KEYCODE + EVDEV_LEFT_CTRL;
    let alt_xkb = FIRST_XKB_KEYCODE + EVDEV_LEFT_ALT;
    let super_xkb = FIRST_XKB_KEYCODE + EVDEV_LEFT_SUPER;
    let _ = writeln!(text, "modifier_map Shift {{ <K{shift_xkb}> }};");
    let _ = writeln!(text, "modifier_map Lock {{ <K{lock_xkb}> }};");
    let _ = writeln!(text, "modifier_map Control {{ <K{ctrl_xkb}> }};");
    let _ = writeln!(text, "modifier_map Mod1 {{ <K{alt_xkb}> }};");
    let _ = writeln!(text, "modifier_map Mod4 {{ <K{super_xkb}> }};");
    text.push_str("};\n};\n");
    text
}

impl Dispatch<zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1, ()> for InputGlobals {
    fn event(
        _: &mut Self,
        _: &zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
        _: zwp_virtual_keyboard_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

trait KeyboardSink {
    fn ensure_keymap(
        &mut self,
        keys: &[KeyId],
        is_cancelled: &impl Fn() -> bool,
    ) -> Result<KeymapUpdate>;
    fn evdev_code(&self, key: &KeyId) -> Option<u32>;
    fn send_code(&mut self, evdev_code: u32, state: wl_keyboard::KeyState) -> Result<()>;
    fn set_modifiers(&mut self, depressed_mask: u32) -> Result<()>;
    fn synchronize(&mut self, failure: &str) -> Result<()>;
    fn is_disconnected(&self) -> bool;
}

pub(crate) struct VirtualKeyboard {
    connection: Connection,
    queue: EventQueue<InputGlobals>,
    globals: InputGlobals,
    keyboard: zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
    installed_keymap: Keymap,
    last_key_sent_at: Option<Instant>,
    disconnected: bool,
}

impl VirtualKeyboard {
    fn connect() -> Result<Self> {
        let (connection, queue, globals) = discover_input_globals()?;
        let seat = globals
            .seat
            .as_ref()
            .ok_or_else(|| anyhow!("Umbriel does not advertise the Wayland seat protocol"))?;
        let manager: &zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1 =
            globals.keyboard_manager.as_ref().ok_or_else(|| {
                anyhow!(
                    "Umbriel does not expose zwp_virtual_keyboard_manager_v1; check for a restricted Wayland session"
                )
            })?;
        let keyboard = manager.create_virtual_keyboard(seat, &queue.handle(), ());
        let mut device = Self {
            connection,
            queue,
            globals,
            keyboard,
            installed_keymap: Keymap::base(),
            last_key_sent_at: None,
            disconnected: false,
        };
        device.install_keymap(Keymap::base())?;
        // Give focused clients a brief moment to bind wl_keyboard and receive wl_keyboard.enter
        // when this virtual keyboard is the first keyboard on a headless/empty seat.
        std::thread::sleep(Duration::from_millis(80));
        Ok(device)
    }

    fn install_keymap(&mut self, keymap: Keymap) -> Result<()> {
        let (descriptor, size) = keymap_descriptor(keymap.text())?;
        self.keyboard
            .keymap(KEYMAP_FORMAT_XKB_V1, descriptor.as_fd(), size);
        self.synchronize("Umbriel rejected the virtual keyboard keymap")?;
        self.installed_keymap = keymap;
        Ok(())
    }

    fn wait_until_socket_is_writable(&self) -> Result<()> {
        let backend = self.connection.backend();
        let socket = backend.poll_fd();
        let mut watched = [PollFd::new(&socket, PollFlags::OUT)];
        let timeout = Timespec {
            tv_sec: SOCKET_WRITABLE_TIMEOUT_SECONDS,
            tv_nsec: 0,
        };
        let ready = poll(&mut watched, Some(&timeout))
            .context("could not wait for Umbriel to accept more input")?;
        if ready == 0 {
            return Err(anyhow!(
                "Umbriel stopped accepting keyboard input for {SOCKET_WRITABLE_TIMEOUT_SECONDS} seconds"
            ));
        }
        Ok(())
    }

    fn flush_waiting_for_room(&mut self, failure: &str) -> Result<()> {
        if self.disconnected {
            return Err(anyhow!(
                "Wayland virtual keyboard connection is already closed"
            ));
        }
        loop {
            match self.connection.flush() {
                Ok(()) => return Ok(()),
                Err(WaylandError::Io(error)) if error.kind() == ErrorKind::WouldBlock => {
                    if let Err(wait_error) = self.wait_until_socket_is_writable() {
                        self.disconnected = true;
                        return Err(wait_error);
                    }
                }
                Err(error) => {
                    self.disconnected = true;
                    return Err(error).context(failure.to_owned());
                }
            }
        }
    }
}

impl KeyboardSink for VirtualKeyboard {
    fn ensure_keymap(
        &mut self,
        keys: &[KeyId],
        is_cancelled: &impl Fn() -> bool,
    ) -> Result<KeymapUpdate> {
        let (next_keymap, update) = self.installed_keymap.with_keys(keys)?;
        match update {
            KeymapUpdate::Reused => Ok(update),
            KeymapUpdate::ExtendedPreservingSlots => {
                self.install_keymap(next_keymap)?;
                Ok(update)
            }
            KeymapUpdate::ReassignedSlots => {
                if let Some(last_sent) = self.last_key_sent_at {
                    self.synchronize("could not flush prior keyboard events before keymap update")?;
                    sleep_cancellable(last_sent + KEYMAP_REASSIGN_SETTLE, is_cancelled)?;
                }
                self.install_keymap(next_keymap)?;
                Ok(update)
            }
        }
    }

    fn evdev_code(&self, key: &KeyId) -> Option<u32> {
        self.installed_keymap.evdev_code(key)
    }

    fn send_code(&mut self, evdev_code: u32, state: wl_keyboard::KeyState) -> Result<()> {
        self.keyboard
            .key(wayland_timestamp_ms(), evdev_code, state as u32);
        self.flush_waiting_for_room("could not send the key event to Umbriel")?;
        self.last_key_sent_at = Some(Instant::now());
        Ok(())
    }

    fn set_modifiers(&mut self, depressed_mask: u32) -> Result<()> {
        self.keyboard.modifiers(depressed_mask, 0, 0, 0);
        self.flush_waiting_for_room("could not send the modifier state to Umbriel")
    }

    fn synchronize(&mut self, failure: &str) -> Result<()> {
        if self.disconnected {
            return Err(anyhow!(
                "Wayland virtual keyboard connection is already closed"
            ));
        }
        if let Err(error) = self.queue.roundtrip(&mut self.globals) {
            self.disconnected = true;
            return Err(error).context(failure.to_owned());
        }
        Ok(())
    }

    fn is_disconnected(&self) -> bool {
        self.disconnected
    }
}

impl Drop for VirtualKeyboard {
    fn drop(&mut self) {
        self.keyboard.destroy();
        let _ = self.connection.flush();
    }
}

fn with_cached_keyboard<K: KeyboardSink, T>(
    slot: &Mutex<Option<K>>,
    connect: impl FnOnce() -> Result<K>,
    action: impl FnOnce(&mut K) -> Result<T>,
) -> Result<T> {
    crate::input::with_cached_device(slot, connect, KeyboardSink::is_disconnected, action)
}

fn with_virtual_keyboard_unlocked<T>(
    action: impl FnOnce(&mut VirtualKeyboard) -> Result<T>,
) -> Result<T> {
    let session = crate::session::current();
    with_cached_keyboard(&session.keyboard, VirtualKeyboard::connect, action)
}

fn with_virtual_keyboard<T>(
    is_cancelled: &impl Fn() -> bool,
    action: impl FnOnce(&mut VirtualKeyboard) -> Result<T>,
) -> Result<T> {
    let session = crate::session::current();
    let _input_guard = session.input_lock.acquire(is_cancelled)?;
    with_virtual_keyboard_unlocked(action)
}

struct ActiveKeyState<'a, K: KeyboardSink> {
    keyboard: &'a mut K,
    held_modifiers: Vec<Modifier>,
    held_keys: Vec<u32>,
    modifiers_dirty: bool,
    cleanup_unconfirmed: bool,
}

const DISCONNECT_CLEANUP_MSG: &str = "Wayland connection was lost while keys/modifiers were \
     held; explicit release could not be confirmed (the compositor clears virtual keyboard state \
     on disconnect)";

impl<'a, K: KeyboardSink> ActiveKeyState<'a, K> {
    fn new(keyboard: &'a mut K) -> Self {
        Self {
            keyboard,
            held_modifiers: Vec::new(),
            held_keys: Vec::new(),
            modifiers_dirty: false,
            cleanup_unconfirmed: false,
        }
    }

    fn press_modifier(&mut self, modifier: Modifier) -> Result<()> {
        self.keyboard
            .send_code(modifier.evdev_code(), wl_keyboard::KeyState::Pressed)?;
        self.held_modifiers.push(modifier);
        self.modifiers_dirty = true;
        let mask = combined_modifier_mask(&self.held_modifiers);
        self.keyboard.set_modifiers(mask)
    }

    fn press_key(&mut self, evdev_code: u32) -> Result<()> {
        self.keyboard
            .send_code(evdev_code, wl_keyboard::KeyState::Pressed)?;
        self.held_keys.push(evdev_code);
        Ok(())
    }

    fn release_last_key(&mut self) -> Result<()> {
        if let Some(evdev_code) = self.held_keys.last().copied() {
            if let Err(err) = self
                .keyboard
                .send_code(evdev_code, wl_keyboard::KeyState::Released)
            {
                self.cleanup_unconfirmed = true;
                return Err(err);
            }
            self.held_keys.pop();
        }
        Ok(())
    }

    fn had_held_inputs(&self) -> bool {
        !self.held_keys.is_empty() || !self.held_modifiers.is_empty() || self.modifiers_dirty
    }

    fn release_inner(&mut self) -> Option<anyhow::Error> {
        if self.keyboard.is_disconnected() {
            if self.had_held_inputs() {
                self.cleanup_unconfirmed = true;
            }
            self.held_keys.clear();
            self.held_modifiers.clear();
            self.modifiers_dirty = false;
            return None;
        }
        let mut first_error: Option<anyhow::Error> = None;
        let mut record = |res: Result<()>, unconfirmed: &mut bool| {
            if let Err(err) = res {
                *unconfirmed = true;
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        };
        while let Some(evdev_code) = self.held_keys.pop() {
            record(
                self.keyboard
                    .send_code(evdev_code, wl_keyboard::KeyState::Released),
                &mut self.cleanup_unconfirmed,
            );
            if self.keyboard.is_disconnected() {
                self.held_keys.clear();
                self.held_modifiers.clear();
                self.modifiers_dirty = false;
                return first_error;
            }
        }
        while let Some(modifier) = self.held_modifiers.pop() {
            record(
                self.keyboard
                    .send_code(modifier.evdev_code(), wl_keyboard::KeyState::Released),
                &mut self.cleanup_unconfirmed,
            );
            let remaining_mask = combined_modifier_mask(&self.held_modifiers);
            if remaining_mask == 0 {
                self.modifiers_dirty = false;
            }
            if self.keyboard.is_disconnected() {
                self.held_modifiers.clear();
                self.modifiers_dirty = false;
                return first_error;
            }
            record(
                self.keyboard.set_modifiers(remaining_mask),
                &mut self.cleanup_unconfirmed,
            );
            if self.keyboard.is_disconnected() {
                self.held_modifiers.clear();
                self.modifiers_dirty = false;
                return first_error;
            }
        }
        if self.modifiers_dirty {
            self.modifiers_dirty = false;
            record(
                self.keyboard.set_modifiers(0),
                &mut self.cleanup_unconfirmed,
            );
        }
        first_error
    }

    fn release_all(mut self) -> Result<()> {
        let first_error = self.release_inner();
        if self.cleanup_unconfirmed || self.keyboard.is_disconnected() {
            return match first_error {
                Some(err) => Err(err.context(DISCONNECT_CLEANUP_MSG)),
                None => Err(anyhow!(DISCONNECT_CLEANUP_MSG)),
            };
        }
        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

impl<K: KeyboardSink> Drop for ActiveKeyState<'_, K> {
    fn drop(&mut self) {
        if self.had_held_inputs() {
            let _ = self.release_inner();
        }
    }
}

fn annotate_disconnect_if_needed(
    outcome: Result<()>,
    had_held: bool,
    disconnected: bool,
) -> Result<()> {
    match outcome {
        Err(err) if had_held && disconnected => Err(err.context(DISCONNECT_CLEANUP_MSG)),
        other => other,
    }
}

fn press_chord_with<K: KeyboardSink>(
    keyboard: &mut K,
    chord: &Chord,
    is_cancelled: &impl Fn() -> bool,
) -> Result<()> {
    if is_cancelled() {
        return Err(anyhow!("key press was cancelled"));
    }
    keyboard.ensure_keymap(std::slice::from_ref(&chord.key), is_cancelled)?;
    let target_code = keyboard
        .evdev_code(&chord.key)
        .ok_or_else(|| anyhow!("key {:?} is missing from the installed keymap", chord.key))?;

    let mut state = ActiveKeyState::new(keyboard);
    let result = (|| -> Result<()> {
        if chord.modifiers.is_empty() {
            // Explicitly reset depressed/latched/locked/group=0 before bare shortcuts
            // so physical layout switches never affect virtual key lookup.
            state.keyboard.set_modifiers(0)?;
        } else {
            for &modifier in &chord.modifiers {
                if is_cancelled() {
                    return Err(anyhow!("key press was cancelled"));
                }
                state.press_modifier(modifier)?;
            }
        }
        if is_cancelled() {
            return Err(anyhow!("key press was cancelled"));
        }
        state.press_key(target_code)?;
        state.release_last_key()?;
        Ok(())
    })();

    let had_held = state.had_held_inputs();
    let release_res = state.release_all();
    let disconnected = keyboard.is_disconnected();
    match result {
        Ok(()) => {
            release_res?;
            keyboard.synchronize("could not confirm the key press reached Umbriel")
        }
        Err(err) => {
            drop(release_res);
            annotate_disconnect_if_needed(Err(err), had_held, disconnected)
        }
    }
}

fn with_held_keys_with<K: KeyboardSink, T>(
    keyboard: &mut K,
    held: &HeldKeys,
    is_cancelled: &impl Fn() -> bool,
    action: impl FnOnce() -> Result<T>,
) -> Result<T> {
    if held.is_empty() {
        return action();
    }
    if is_cancelled() {
        return Err(anyhow!("operation was cancelled"));
    }
    keyboard.ensure_keymap(&held.keys, is_cancelled)?;
    let mut key_codes = Vec::with_capacity(held.keys.len());
    for key in &held.keys {
        let code = keyboard
            .evdev_code(key)
            .ok_or_else(|| anyhow!("key {key:?} is missing from the installed keymap"))?;
        key_codes.push(code);
    }

    let mut state = ActiveKeyState::new(keyboard);
    let setup = (|| -> Result<()> {
        for &modifier in &held.modifiers {
            if is_cancelled() {
                return Err(anyhow!("operation was cancelled"));
            }
            state.press_modifier(modifier)?;
        }
        for code in key_codes {
            if is_cancelled() {
                return Err(anyhow!("operation was cancelled"));
            }
            state.press_key(code)?;
        }
        state
            .keyboard
            .synchronize("could not confirm held keys reached Umbriel")?;
        if state.had_held_inputs() {
            // Compatibility measure: allow Wayland clients to process modifier/key press
            // events before pointer events arrive on the virtual pointer.
            sleep_cancellable(Instant::now() + Duration::from_millis(20), is_cancelled)?;
        }
        Ok(())
    })();

    if let Err(err) = setup {
        let had_held = state.had_held_inputs();
        drop(state);
        let disconnected = keyboard.is_disconnected();
        annotate_disconnect_if_needed(Err(err), had_held, disconnected)?;
        unreachable!();
    }

    let action_result = action();
    let had_held = state.had_held_inputs();
    let release_res = state.release_all();
    let disconnected = keyboard.is_disconnected();

    match action_result {
        Ok(value) => {
            release_res?;
            keyboard.synchronize("could not confirm held keys were released in Umbriel")?;
            Ok(value)
        }
        Err(err) => {
            drop(release_res);
            annotate_disconnect_if_needed(Err(err), had_held, disconnected)?;
            unreachable!();
        }
    }
}

pub(crate) fn with_held_keys_unlocked<T>(
    held: &HeldKeys,
    is_cancelled: &impl Fn() -> bool,
    action: impl FnOnce() -> Result<T>,
) -> Result<T> {
    if held.is_empty() {
        return action();
    }
    with_virtual_keyboard_unlocked(|keyboard| {
        with_held_keys_with(keyboard, held, is_cancelled, action)
    })
}

fn type_text_with<K: KeyboardSink>(
    keyboard: &mut K,
    text: &str,
    delay_ms: u32,
    is_cancelled: &impl Fn() -> bool,
    check_target: &impl Fn() -> Result<()>,
) -> Result<()> {
    let keys_per_chunk = split_into_keymap_sized_chunks(text)
        .into_iter()
        .map(keys_for_text)
        .collect::<Result<Vec<_>>>()?;
    if keys_per_chunk.is_empty() {
        return Ok(());
    }
    let mut last_target_check = Instant::now();
    check_target()?;
    for keys in keys_per_chunk {
        if is_cancelled() {
            return Err(anyhow!("typing was cancelled"));
        }
        check_target()?;
        keyboard.ensure_keymap(&keys, is_cancelled)?;
        let mut state = ActiveKeyState::new(keyboard);
        state.keyboard.set_modifiers(0)?;
        for key in &keys {
            if is_cancelled() {
                return Err(anyhow!("typing was cancelled"));
            }
            if last_target_check.elapsed() >= TARGET_CHECK_INTERVAL {
                check_target()?;
                last_target_check = Instant::now();
            }
            let code = state
                .keyboard
                .evdev_code(key)
                .ok_or_else(|| anyhow!("key {key:?} is missing from the installed keymap"))?;
            state.press_key(code)?;
            state.release_last_key()?;
            if delay_ms > 0 {
                sleep_cancellable(
                    Instant::now() + Duration::from_millis(u64::from(delay_ms)),
                    is_cancelled,
                )?;
            }
        }
        state.release_all()?;
    }
    keyboard.synchronize("could not confirm the typed text reached Umbriel")
}

fn keymap_descriptor(keymap_text: &str) -> Result<(OwnedFd, u32)> {
    let descriptor = memfd_create("umbriel-mcp-keymap", MemfdFlags::CLOEXEC)
        .context("could not create a keymap buffer")?;
    let mut file = File::from(descriptor);
    file.write_all(keymap_text.as_bytes())
        .and_then(|()| file.write_all(&[0]))
        .context("could not write the keymap buffer")?;
    let size = u32::try_from(keymap_text.len() + 1).context("keymap is too large")?;
    Ok((file.into(), size))
}

pub(crate) fn type_text_unlocked(
    text: &str,
    delay_ms: u32,
    is_cancelled: &impl Fn() -> bool,
    check_target: &impl Fn() -> Result<()>,
) -> Result<()> {
    for chunk in split_into_keymap_sized_chunks(text) {
        keys_for_text(chunk)?;
    }
    with_virtual_keyboard_unlocked(|keyboard| {
        type_text_with(keyboard, text, delay_ms, is_cancelled, check_target)
    })
}

pub(crate) fn press_keys_unlocked(chord: &str, is_cancelled: &impl Fn() -> bool) -> Result<()> {
    let chord = parse_chord(chord)?;
    with_virtual_keyboard_unlocked(|keyboard| press_chord_with(keyboard, &chord, is_cancelled))
}

pub fn type_text(
    text: &str,
    delay_ms: u32,
    is_cancelled: impl Fn() -> bool,
    check_target: impl Fn() -> Result<()>,
) -> Result<()> {
    // Validate text before acquiring the input lock or connecting to Wayland.
    for chunk in split_into_keymap_sized_chunks(text) {
        keys_for_text(chunk)?;
    }
    with_virtual_keyboard(&is_cancelled, |keyboard| {
        type_text_with(keyboard, text, delay_ms, &is_cancelled, &check_target)
    })
}

pub fn press_keys(chord: &str, is_cancelled: impl Fn() -> bool) -> Result<()> {
    let chord = parse_chord(chord)?;
    with_virtual_keyboard(&is_cancelled, |keyboard| {
        press_chord_with(keyboard, &chord, &is_cancelled)
    })
}

#[cfg(test)]
mod tests {
    use super::{
        EVDEV_LEFT_ALT, EVDEV_LEFT_CTRL, EVDEV_LEFT_SHIFT, EVDEV_LEFT_SUPER, KeyId, KeyboardSink,
        Keymap, KeymapUpdate, Modifier, combined_modifier_mask, keys_for_text,
        keysym_name_for_character, parse_chord, press_chord_with, split_into_keymap_sized_chunks,
        standard_base_entries, type_text_with, with_cached_keyboard,
    };
    use anyhow::{Result, anyhow};
    use std::collections::HashSet;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wayland_client::protocol::wl_keyboard::KeyState;

    fn distinct_cjk_text(count: usize) -> String {
        (0..count as u32)
            .map(|offset| char::from_u32(0x4E00 + offset).expect("valid CJK code point"))
            .collect()
    }

    #[derive(Debug, PartialEq, Eq)]
    enum KeyEvent {
        Keymap(KeymapUpdate),
        Press(u32),
        Release(u32),
        Modifiers(u32),
        Sync,
    }

    struct FakeKeyboard {
        keymap: Keymap,
        events: Vec<KeyEvent>,
        fail_on_key_send: Option<usize>,
        panic_on_key_send: Option<usize>,
        disconnect_on_key_send: Option<usize>,
        send_count: usize,
        disconnected: bool,
    }

    impl FakeKeyboard {
        fn new() -> Self {
            Self {
                keymap: Keymap::base(),
                events: Vec::new(),
                fail_on_key_send: None,
                panic_on_key_send: None,
                disconnect_on_key_send: None,
                send_count: 0,
                disconnected: false,
            }
        }
    }

    impl KeyboardSink for FakeKeyboard {
        fn ensure_keymap(
            &mut self,
            keys: &[KeyId],
            _is_cancelled: &impl Fn() -> bool,
        ) -> Result<KeymapUpdate> {
            let (next, update) = self.keymap.with_keys(keys)?;
            self.keymap = next;
            self.events.push(KeyEvent::Keymap(update));
            Ok(update)
        }

        fn evdev_code(&self, key: &KeyId) -> Option<u32> {
            self.keymap.evdev_code(key)
        }

        fn send_code(&mut self, evdev_code: u32, state: KeyState) -> Result<()> {
            self.send_count += 1;
            if self.panic_on_key_send == Some(self.send_count) {
                panic!("simulated keyboard panic");
            }
            if self.disconnect_on_key_send == Some(self.send_count) {
                self.disconnected = true;
                return Err(anyhow!("broken Wayland pipe"));
            }
            if self.fail_on_key_send == Some(self.send_count) {
                return Err(anyhow!("key send failed"));
            }
            self.events.push(match state {
                KeyState::Pressed => KeyEvent::Press(evdev_code),
                KeyState::Released => KeyEvent::Release(evdev_code),
                _ => unreachable!(),
            });
            if self.disconnected {
                return Err(anyhow!("broken Wayland pipe"));
            }
            Ok(())
        }

        fn set_modifiers(&mut self, depressed_mask: u32) -> Result<()> {
            self.events.push(KeyEvent::Modifiers(depressed_mask));
            if self.disconnected {
                return Err(anyhow!("broken Wayland pipe"));
            }
            Ok(())
        }

        fn synchronize(&mut self, _failure: &str) -> Result<()> {
            self.events.push(KeyEvent::Sync);
            Ok(())
        }

        fn is_disconnected(&self) -> bool {
            self.disconnected
        }
    }

    #[test]
    fn a_chord_has_modifiers_then_one_key() {
        let chord = parse_chord("ctrl+d").unwrap();
        assert_eq!(chord.modifiers, vec![Modifier::Control]);
        assert_eq!(chord.key, KeyId::Letter('d'));

        let chord = parse_chord("Ctrl+Shift+Tab").unwrap();
        assert_eq!(chord.modifiers, vec![Modifier::Control, Modifier::Shift]);
        assert_eq!(chord.key, KeyId::Named("Tab"));
    }

    #[test]
    fn modified_chords_ignore_letter_case_while_bare_uppercase_implies_shift() {
        let ctrl_n = parse_chord("Ctrl+N").unwrap();
        assert_eq!(ctrl_n.modifiers, vec![Modifier::Control]);
        assert_eq!(ctrl_n.key, KeyId::Letter('n'));

        let ctrl_shift_n = parse_chord("Ctrl+Shift+N").unwrap();
        assert_eq!(
            ctrl_shift_n.modifiers,
            vec![Modifier::Control, Modifier::Shift]
        );
        assert_eq!(ctrl_shift_n.key, KeyId::Letter('n'));

        let alt_f = parse_chord("Alt+F").unwrap();
        assert_eq!(alt_f.modifiers, vec![Modifier::Alt]);
        assert_eq!(alt_f.key, KeyId::Letter('f'));

        let bare_upper = parse_chord("A").unwrap();
        assert_eq!(bare_upper.modifiers, vec![Modifier::Shift]);
        assert_eq!(bare_upper.key, KeyId::Letter('a'));

        let bare_lower = parse_chord("a").unwrap();
        assert!(bare_lower.modifiers.is_empty());
        assert_eq!(bare_lower.key, KeyId::Letter('a'));
    }

    #[test]
    fn modifier_masks_use_the_standard_xkb_modifier_bits() {
        assert_eq!(Modifier::Shift.mask(), 1 << 0);
        assert_eq!(Modifier::Control.mask(), 1 << 2);
        assert_eq!(Modifier::Alt.mask(), 1 << 3);
        assert_eq!(Modifier::Super.mask(), 1 << 6);
        assert_eq!(
            combined_modifier_mask(&[Modifier::Control, Modifier::Shift]),
            0b101
        );
        assert_eq!(combined_modifier_mask(&[]), 0);
    }

    #[test]
    fn modifier_names_have_common_aliases() {
        for alias in ["super", "Meta", "WIN", "logo", "command"] {
            let chord = parse_chord(&format!("{alias}+q")).unwrap();
            assert_eq!(chord.modifiers, vec![Modifier::Super], "{alias}");
        }
        assert_eq!(
            parse_chord("control+alt+x").unwrap().modifiers,
            vec![Modifier::Control, Modifier::Alt]
        );
    }

    #[test]
    fn named_keys_have_common_aliases_and_function_keys_reach_f24() {
        let named = |name: &str| parse_chord(name).unwrap().key;
        assert_eq!(named("enter"), KeyId::Named("Return"));
        assert_eq!(named("Return"), KeyId::Named("Return"));
        assert_eq!(named("esc"), KeyId::Named("Escape"));
        assert_eq!(named("page_down"), KeyId::Named("Next"));
        assert_eq!(named("PageUp"), KeyId::Named("Prior"));
        assert_eq!(named("LeftArrow"), KeyId::Named("Left"));
        assert_eq!(named("del"), KeyId::Named("Delete"));
        assert_eq!(named("F1"), KeyId::Named("F1"));
        assert_eq!(named("f24"), KeyId::Named("F24"));
        assert!(parse_chord("f25").is_err());
        assert!(parse_chord("f0").is_err());
    }

    #[test]
    fn punctuation_keys_are_plain_characters() {
        assert_eq!(parse_chord("ctrl+/").unwrap().key, KeyId::Character('/'));
        assert_eq!(parse_chord("alt+1").unwrap().key, KeyId::Character('1'));
    }

    #[test]
    fn malformed_chords_are_rejected_with_the_chord_in_the_message() {
        for chord in [
            "",
            "ctrl",
            "ctrl+shift",
            "a+b",
            "not-a-key",
            "ctrl+nonsense",
        ] {
            let error = parse_chord(chord).unwrap_err().to_string();
            assert!(
                error.contains("key"),
                "chord {chord:?} should explain the key problem, got: {error}"
            );
        }
    }

    #[test]
    fn text_becomes_standard_keys_where_possible_and_named_keys_for_whitespace() {
        assert_eq!(
            keys_for_text("a b\nc\tÉ").unwrap(),
            vec![
                KeyId::Letter('a'),
                KeyId::Named("space"),
                KeyId::Letter('b'),
                KeyId::Named("Return"),
                KeyId::Letter('c'),
                KeyId::Named("Tab"),
                KeyId::Character('É'),
            ]
        );
    }

    #[test]
    fn carriage_returns_are_dropped_so_windows_newlines_type_one_return() {
        assert_eq!(
            keys_for_text("x\r\ny").unwrap(),
            vec![
                KeyId::Letter('x'),
                KeyId::Named("Return"),
                KeyId::Letter('y'),
            ]
        );
    }

    #[test]
    fn other_control_characters_cannot_be_typed() {
        let error = keys_for_text("bell\u{7}").unwrap_err().to_string();
        assert!(error.contains("control character"), "{error}");
    }

    #[test]
    fn unicode_keysyms_are_named_by_code_point() {
        assert_eq!(keysym_name_for_character('A'), "U0041");
        assert_eq!(keysym_name_for_character(' '), "U0020");
        assert_eq!(keysym_name_for_character('é'), "U00E9");
        assert_eq!(keysym_name_for_character('✓'), "U2713");
        assert_eq!(keysym_name_for_character('😀'), "U1F600");
    }

    #[test]
    fn standard_base_evdev_codes_are_unique_non_zero_and_match_linux_evdev() {
        let entries = standard_base_entries();
        let mut seen_keys = HashSet::new();
        let mut seen_codes = HashSet::new();
        for (key, code) in &entries {
            assert!(
                *code >= 1 && *code <= 247,
                "invalid evdev {code} for {key:?}"
            );
            assert!(seen_keys.insert(key), "duplicate base key {key:?}");
            assert!(seen_codes.insert(*code), "duplicate evdev code {code}");
        }
        let base = Keymap::base();
        assert_eq!(base.evdev_code(&KeyId::Named("Control_L")), Some(29));
        assert_eq!(base.evdev_code(&KeyId::Named("Shift_L")), Some(42));
        assert_eq!(base.evdev_code(&KeyId::Named("Alt_L")), Some(56));
        assert_eq!(base.evdev_code(&KeyId::Named("Super_L")), Some(125));
        assert_eq!(base.evdev_code(&KeyId::Named("Return")), Some(28));
        assert_eq!(base.evdev_code(&KeyId::Letter('n')), Some(49));
        assert_eq!(base.evdev_code(&KeyId::Letter('a')), Some(30));
    }

    #[test]
    fn the_keymap_is_a_complete_xkb_description_with_modifier_maps_and_virtual_modifiers() {
        let keymap = Keymap::base();
        let text = keymap.text();
        assert!(text.starts_with("xkb_keymap {"));
        for section in [
            "xkb_keycodes",
            "xkb_types",
            "xkb_compat",
            "xkb_symbols",
            "virtual_modifiers Alt, Super;",
            "modifier_map Shift",
            "modifier_map Control",
            "modifier_map Mod1",
            "modifier_map Mod4",
            "SetMods(modifiers = Control)",
        ] {
            assert!(text.contains(section), "missing {section}");
        }
        for keysym in ["Return", "F24", "Prior", "Caps_Lock", "Control_L", "Alt_L"] {
            assert!(text.contains(keysym), "missing {keysym}");
        }
    }

    #[test]
    fn extra_unicode_characters_preserve_standard_evdev_codes_and_avoid_modifiers() {
        let keys = [
            KeyId::Character('é'),
            KeyId::Character('😀'),
            KeyId::Letter('d'),
        ];
        let keymap = Keymap::build(&keys).unwrap();
        assert!(keymap.text().contains("U00E9"));
        assert!(keymap.text().contains("U1F600"));
        assert_eq!(keymap.evdev_code(&KeyId::Letter('d')), Some(32));

        let modifier_codes = [
            0,
            EVDEV_LEFT_CTRL,
            EVDEV_LEFT_SHIFT,
            EVDEV_LEFT_ALT,
            EVDEV_LEFT_SUPER,
            54,
            97,
            100,
            126,
        ];
        for key in [&KeyId::Character('é'), &KeyId::Character('😀')] {
            let code = keymap.evdev_code(key).unwrap();
            assert!(
                !modifier_codes.contains(&code),
                "dynamic code collided: {code}"
            );
        }
    }

    #[test]
    fn extending_a_keymap_with_unicode_preserves_all_existing_slots() {
        let base = Keymap::base();
        let (first, update1) = base.with_keys(&[KeyId::Character('✓')]).unwrap();
        assert_eq!(update1, KeymapUpdate::ExtendedPreservingSlots);
        let check_code = first.evdev_code(&KeyId::Character('✓')).unwrap();

        let (second, update2) = first.with_keys(&[KeyId::Character('😀')]).unwrap();
        assert_eq!(update2, KeymapUpdate::ExtendedPreservingSlots);
        assert_eq!(second.evdev_code(&KeyId::Character('✓')), Some(check_code));
        assert_eq!(second.evdev_code(&KeyId::Letter('n')), Some(49));

        let (_, update3) = second.with_keys(&[KeyId::Letter('n')]).unwrap();
        assert_eq!(update3, KeymapUpdate::Reused);
    }

    #[test]
    fn a_keymap_refuses_more_dynamic_characters_than_its_pool() {
        let too_many: Vec<KeyId> = distinct_cjk_text(Keymap::character_capacity() + 1)
            .chars()
            .map(KeyId::Character)
            .collect();
        assert!(Keymap::build(&too_many).is_err());

        let exactly_fitting: Vec<KeyId> = distinct_cjk_text(Keymap::character_capacity())
            .chars()
            .map(KeyId::Character)
            .collect();
        assert!(Keymap::build(&exactly_fitting).is_ok());
    }

    #[test]
    fn short_text_is_a_single_chunk() {
        assert_eq!(
            split_into_keymap_sized_chunks("hello hello"),
            vec!["hello hello"]
        );
        assert_eq!(split_into_keymap_sized_chunks(""), Vec::<&str>::new());
    }

    #[test]
    fn long_varied_text_is_split_into_chunks_that_each_fit_one_keymap() {
        let text = format!(
            "{}{}",
            distinct_cjk_text(Keymap::character_capacity() * 2 + 10),
            "tail"
        );
        let chunks = split_into_keymap_sized_chunks(&text);

        assert!(chunks.len() >= 3);
        assert_eq!(chunks.concat(), text);
        for chunk in chunks {
            let keys = keys_for_text(chunk).unwrap();
            assert!(Keymap::build(&keys).is_ok());
        }
    }

    #[test]
    fn chord_ordering_cleanup_cancel_panic_and_held_keys_work() {
        // 1. Hardware order + base keymap reuse.
        let mut kb = FakeKeyboard::new();
        let chord = parse_chord("Ctrl+Shift+N").unwrap();
        press_chord_with(&mut kb, &chord, &|| false).unwrap();
        assert_eq!(
            kb.events,
            vec![
                KeyEvent::Keymap(KeymapUpdate::Reused),
                KeyEvent::Press(EVDEV_LEFT_CTRL),
                KeyEvent::Modifiers(Modifier::Control.mask()),
                KeyEvent::Press(EVDEV_LEFT_SHIFT),
                KeyEvent::Modifiers(Modifier::Control.mask() | Modifier::Shift.mask()),
                KeyEvent::Press(49),
                KeyEvent::Release(49),
                KeyEvent::Release(EVDEV_LEFT_SHIFT),
                KeyEvent::Modifiers(Modifier::Control.mask()),
                KeyEvent::Release(EVDEV_LEFT_CTRL),
                KeyEvent::Modifiers(0),
                KeyEvent::Sync,
            ]
        );

        // 2. Target key failure unwinds modifiers in reverse.
        let mut kb_err = FakeKeyboard::new();
        kb_err.fail_on_key_send = Some(3);
        assert!(
            press_chord_with(&mut kb_err, &chord, &|| false)
                .unwrap_err()
                .to_string()
                .contains("key send failed")
        );
        assert_eq!(
            kb_err.events,
            vec![
                KeyEvent::Keymap(KeymapUpdate::Reused),
                KeyEvent::Press(EVDEV_LEFT_CTRL),
                KeyEvent::Modifiers(Modifier::Control.mask()),
                KeyEvent::Press(EVDEV_LEFT_SHIFT),
                KeyEvent::Modifiers(Modifier::Control.mask() | Modifier::Shift.mask()),
                KeyEvent::Release(EVDEV_LEFT_SHIFT),
                KeyEvent::Modifiers(Modifier::Control.mask()),
                KeyEvent::Release(EVDEV_LEFT_CTRL),
                KeyEvent::Modifiers(0),
            ]
        );

        // 3. Panic releases target and modifiers via Drop.
        let mut kb_panic = FakeKeyboard::new();
        kb_panic.panic_on_key_send = Some(3);
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _ = press_chord_with(&mut kb_panic, &parse_chord("Ctrl+N").unwrap(), &|| false);
            }))
            .is_err()
        );
        assert_eq!(kb_panic.events.last(), Some(&KeyEvent::Modifiers(0)));
        assert!(
            kb_panic.events.contains(&KeyEvent::Release(49))
                && kb_panic
                    .events
                    .contains(&KeyEvent::Release(EVDEV_LEFT_CTRL))
        );

        // 4. Cancellation after modifier press releases modifiers.
        let mut kb_cancel = FakeKeyboard::new();
        let calls = AtomicUsize::new(0);
        assert!(
            press_chord_with(&mut kb_cancel, &parse_chord("Ctrl+N").unwrap(), &|| calls
                .fetch_add(1, Ordering::SeqCst)
                >= 2)
            .unwrap_err()
            .to_string()
            .contains("cancelled")
        );
        assert!(
            kb_cancel.events.contains(&KeyEvent::Press(EVDEV_LEFT_CTRL))
                && kb_cancel
                    .events
                    .contains(&KeyEvent::Release(EVDEV_LEFT_CTRL))
                && kb_cancel.events.last() == Some(&KeyEvent::Modifiers(0))
        );

        // 5. type_text cancellation + target loss abort.
        let mut kb_type = FakeKeyboard::new();
        let checks = AtomicUsize::new(0);
        assert!(
            type_text_with(
                &mut kb_type,
                "abcdef",
                0,
                &|| checks.fetch_add(1, Ordering::SeqCst) >= 3,
                &|| Ok(())
            )
            .unwrap_err()
            .to_string()
            .contains("cancelled")
        );
        let presses = kb_type
            .events
            .iter()
            .filter(|e| matches!(e, KeyEvent::Press(_)))
            .count();
        let releases = kb_type
            .events
            .iter()
            .filter(|e| matches!(e, KeyEvent::Release(_)))
            .count();
        assert!(presses == releases && presses < 6);
        let mut kb_target = FakeKeyboard::new();
        let tcalls = AtomicUsize::new(0);
        assert!(
            type_text_with(&mut kb_target, "abcdef", 0, &|| false, &|| if tcalls
                .fetch_add(1, Ordering::SeqCst)
                >= 1
            {
                Err(anyhow!("target lost focus"))
            } else {
                Ok(())
            })
            .unwrap_err()
            .to_string()
            .contains("target lost focus")
        );

        // 6. Held keys validation, reverse cleanup, and idempotent release_inner/Drop.
        let held = super::parse_held_keys(
            Some(&["ctrl".into(), "shift".into(), "ctrl".into()]),
            Some(&["space".into(), "a".into(), "space".into()]),
        )
        .unwrap();
        assert_eq!(
            (&held.modifiers, &held.keys),
            (
                &vec![Modifier::Control, Modifier::Shift],
                &vec![KeyId::Named("space"), KeyId::Letter('a')]
            )
        );
        assert!(super::parse_held_keys(Some(&["space".into()]), None).is_err());
        assert!(super::parse_held_keys(None, Some(&["ctrl".into()])).is_err());
        assert!(
            super::parse_held_keys(None, Some(&vec!["a".into(); super::MAX_HOLD_KEYS + 1]))
                .is_err()
        );

        let mut kb_held = FakeKeyboard::new();
        assert!(
            super::with_held_keys_with(&mut kb_held, &held, &|| false, || -> Result<()> {
                Err(anyhow!("drag aborted"))
            })
            .unwrap_err()
            .to_string()
            .contains("drag aborted")
        );
        assert_eq!(
            kb_held.events,
            vec![
                KeyEvent::Keymap(KeymapUpdate::Reused),
                KeyEvent::Press(EVDEV_LEFT_CTRL),
                KeyEvent::Modifiers(Modifier::Control.mask()),
                KeyEvent::Press(EVDEV_LEFT_SHIFT),
                KeyEvent::Modifiers(Modifier::Control.mask() | Modifier::Shift.mask()),
                KeyEvent::Press(57),
                KeyEvent::Press(30),
                KeyEvent::Sync,
                KeyEvent::Release(30),
                KeyEvent::Release(57),
                KeyEvent::Release(EVDEV_LEFT_SHIFT),
                KeyEvent::Modifiers(Modifier::Control.mask()),
                KeyEvent::Release(EVDEV_LEFT_CTRL),
                KeyEvent::Modifiers(0),
            ]
        );

        let mut kb_idemp = FakeKeyboard::new();
        {
            let mut st = super::ActiveKeyState::new(&mut kb_idemp);
            st.press_modifier(Modifier::Control).unwrap();
            st.press_key(49).unwrap();
            assert!(st.had_held_inputs() && st.release_inner().is_none() && !st.had_held_inputs());
        }
        assert_eq!(
            kb_idemp.events,
            vec![
                KeyEvent::Press(EVDEV_LEFT_CTRL),
                KeyEvent::Modifiers(Modifier::Control.mask()),
                KeyEvent::Press(49),
                KeyEvent::Release(49),
                KeyEvent::Release(EVDEV_LEFT_CTRL),
                KeyEvent::Modifiers(0),
            ]
        );
    }

    #[test]
    fn disconnected_keyboard_evicts_cached_device_short_circuits_release_and_reconnects() {
        let slot: Mutex<Option<FakeKeyboard>> = Mutex::new(None);
        let (connects, sends_after) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let chord = parse_chord("Ctrl+Shift+N").unwrap();
        let error = with_cached_keyboard(
            &slot,
            || {
                connects.fetch_add(1, Ordering::SeqCst);
                let mut kb = FakeKeyboard::new();
                kb.disconnect_on_key_send = Some(3);
                Ok(kb)
            },
            |kb| {
                let res = press_chord_with(kb, &chord, &|| false);
                sends_after.store(kb.send_count, Ordering::SeqCst);
                res
            },
        )
        .unwrap_err();
        assert_eq!(sends_after.load(Ordering::SeqCst), 3);
        assert!(
            format!("{error:#}").contains("broken Wayland pipe")
                && error.to_string().contains("could not be confirmed")
        );
        assert!(slot.lock().unwrap().is_none());

        with_cached_keyboard(
            &slot,
            || {
                connects.fetch_add(1, Ordering::SeqCst);
                Ok(FakeKeyboard::new())
            },
            |kb| press_chord_with(kb, &chord, &|| false),
        )
        .unwrap();
        assert_eq!(connects.load(Ordering::SeqCst), 2);
        assert!(slot.lock().unwrap().is_some());
    }

    #[test]
    fn literal_plus_punctuation_two_level_xkb_and_bare_chord_group_reset() {
        let plus = parse_chord("Ctrl++").unwrap();
        assert_eq!(
            (&plus.modifiers, &plus.key),
            (&vec![Modifier::Control], &KeyId::Character('+'))
        );
        assert_eq!(parse_chord("Ctrl+plus").unwrap(), plus);
        assert_eq!(
            parse_chord("+").unwrap(),
            super::Chord {
                modifiers: vec![],
                key: KeyId::Character('+')
            }
        );
        assert_eq!(
            parse_chord("Ctrl+minus").unwrap(),
            super::Chord {
                modifiers: vec![Modifier::Control],
                key: KeyId::Character('-')
            }
        );
        assert_eq!(
            parse_chord("bracketleft").unwrap(),
            super::Chord {
                modifiers: vec![],
                key: KeyId::Character('[')
            }
        );

        let base = Keymap::base();
        assert!(
            base.text().contains("type \"TWO_LEVEL\"")
                && base.text().contains("U003D, U002B")
                && base.text().contains("U0031, U0021")
        );
        let mut kb = FakeKeyboard::new();
        press_chord_with(&mut kb, &parse_chord("b").unwrap(), &|| false).unwrap();
        assert_eq!(
            kb.events,
            vec![
                KeyEvent::Keymap(KeymapUpdate::Reused),
                KeyEvent::Modifiers(0),
                KeyEvent::Press(48),
                KeyEvent::Release(48),
                KeyEvent::Sync
            ]
        );
    }
}
