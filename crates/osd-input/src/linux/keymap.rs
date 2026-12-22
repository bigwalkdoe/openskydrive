//! Linux keysym mapping for the US ANSI layout.
//!
//! macOS virtual keycodes are mapped to Linux keysyms. Free text is typed as
//! keysyms and shortcuts go through this table too, so the executor needs no
//! changes. The Fn key has no Linux equivalent here and is refused.

// Some helpers here are exercised by tests and are not called by the library
// itself; the library build would otherwise flag them as dead code.
#![allow(dead_code)]

use osd_command::{Key, Modifiers, NamedKey};

/// A Linux modifier key, as produced for the macOS modifier keycodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Modifier {
    /// The Super/Windows key, macOS Command.
    Super,
    /// Control.
    Control,
    /// Alt, macOS Option.
    Alt,
    /// Shift.
    Shift,
}

/// Linux keysym values (X11 keysyms).
mod keysym {
    /// Printable ASCII keysyms equal their code point.
    pub const fn ascii(ch: char) -> i32 {
        ch as i32
    }

    pub const RETURN: i32 = 0xFF0D;
    pub const TAB: i32 = 0xFF09;
    pub const BACKSPACE: i32 = 0xFF08;
    pub const ESCAPE: i32 = 0xFF1B;
    pub const DELETE: i32 = 0xFFFF;
    pub const LEFT: i32 = 0xFF51;
    pub const RIGHT: i32 = 0xFF53;
    pub const UP: i32 = 0xFF52;
    pub const DOWN: i32 = 0xFF54;
    pub const HOME: i32 = 0xFF50;
    pub const END: i32 = 0xFF57;
    pub const PAGE_UP: i32 = 0xFF55;
    pub const PAGE_DOWN: i32 = 0xFF56;

    pub const fn function(index: u8) -> i32 {
        0xFFBE + index as i32
    }

    pub const SUPER_L: i32 = 0xFFEB;
    pub const CONTROL_L: i32 = 0xFFE3;
    pub const ALT_L: i32 = 0xFFE9;
    pub const SHIFT_L: i32 = 0xFFE1;
}

/// Named keycodes, matching the macOS table in `crate::keymap`.
const NAMED: &[(u16, i32)] = &[
    (0x24, keysym::RETURN),
    (0x30, keysym::TAB),
    (0x31, keysym::ascii(' ')),
    (0x33, keysym::BACKSPACE),
    (0x75, keysym::DELETE),
    (0x35, keysym::ESCAPE),
    (0x7B, keysym::LEFT),
    (0x7C, keysym::RIGHT),
    (0x7D, keysym::DOWN),
    (0x7E, keysym::UP),
    (0x73, keysym::HOME),
    (0x77, keysym::END),
    (0x74, keysym::PAGE_UP),
    (0x79, keysym::PAGE_DOWN),
];

/// Function keys F1 to F20, matching the macOS FUNCTION_KEYS table.
const FUNCTION: &[(u16, i32)] = &[
    (0x7A, keysym::function(1)),
    (0x78, keysym::function(2)),
    (0x63, keysym::function(3)),
    (0x76, keysym::function(4)),
    (0x60, keysym::function(5)),
    (0x61, keysym::function(6)),
    (0x62, keysym::function(7)),
    (0x64, keysym::function(8)),
    (0x65, keysym::function(9)),
    (0x6D, keysym::function(10)),
    (0x67, keysym::function(11)),
    (0x6F, keysym::function(12)),
    (0x69, keysym::function(13)),
    (0x6B, keysym::function(14)),
    (0x71, keysym::function(15)),
    (0x6A, keysym::function(16)),
    (0x40, keysym::function(17)),
    (0x4F, keysym::function(18)),
    (0x50, keysym::function(19)),
    (0x5A, keysym::function(20)),
];

/// Unshifted characters on the US ANSI layout and their keycodes, matching the
/// macOS PLAIN table.
pub(crate) const PLAIN: &[(char, u16)] = &[
    ('a', 0x00),
    ('s', 0x01),
    ('d', 0x02),
    ('f', 0x03),
    ('h', 0x04),
    ('g', 0x05),
    ('z', 0x06),
    ('x', 0x07),
    ('c', 0x08),
    ('v', 0x09),
    ('b', 0x0B),
    ('q', 0x0C),
    ('w', 0x0D),
    ('e', 0x0E),
    ('r', 0x0F),
    ('y', 0x10),
    ('t', 0x11),
    ('1', 0x12),
    ('2', 0x13),
    ('3', 0x14),
    ('4', 0x15),
    ('6', 0x16),
    ('5', 0x17),
    ('=', 0x18),
    ('9', 0x19),
    ('7', 0x1A),
    ('-', 0x1B),
    ('8', 0x1C),
    ('0', 0x1D),
    (']', 0x1E),
    ('o', 0x1F),
    ('u', 0x20),
    ('[', 0x21),
    ('i', 0x22),
    ('p', 0x23),
    ('l', 0x25),
    ('j', 0x26),
    ('\'', 0x27),
    ('k', 0x28),
    (';', 0x29),
    ('\\', 0x2A),
    (',', 0x2B),
    ('/', 0x2C),
    ('n', 0x2D),
    ('m', 0x2E),
    ('.', 0x2F),
    ('`', 0x32),
    (' ', 0x31),
];

/// Shifted characters and the unshifted character on the same key.
const SHIFTED: &[(char, char)] = &[
    ('!', '1'),
    ('@', '2'),
    ('#', '3'),
    ('$', '4'),
    ('%', '5'),
    ('^', '6'),
    ('&', '7'),
    ('*', '8'),
    ('(', '9'),
    (')', '0'),
    ('_', '-'),
    ('+', '='),
    ('{', '['),
    ('}', ']'),
    ('|', '\\'),
    (':', ';'),
    ('"', '\''),
    ('<', ','),
    ('>', '.'),
    ('?', '/'),
    ('~', '`'),
];

/// Keysyms that produce a printable character, in one table for lookups both ways.
const KEYSYM_TO_CHAR: &[(i32, char)] = &[
    (keysym::ascii('a'), 'a'),
    (keysym::ascii('s'), 's'),
    (keysym::ascii('d'), 'd'),
    (keysym::ascii('f'), 'f'),
    (keysym::ascii('h'), 'h'),
    (keysym::ascii('g'), 'g'),
    (keysym::ascii('z'), 'z'),
    (keysym::ascii('x'), 'x'),
    (keysym::ascii('c'), 'c'),
    (keysym::ascii('v'), 'v'),
    (keysym::ascii('b'), 'b'),
    (keysym::ascii('q'), 'q'),
    (keysym::ascii('w'), 'w'),
    (keysym::ascii('e'), 'e'),
    (keysym::ascii('r'), 'r'),
    (keysym::ascii('y'), 'y'),
    (keysym::ascii('t'), 't'),
    (keysym::ascii('1'), '1'),
    (keysym::ascii('2'), '2'),
    (keysym::ascii('3'), '3'),
    (keysym::ascii('4'), '4'),
    (keysym::ascii('6'), '6'),
    (keysym::ascii('5'), '5'),
    (keysym::ascii('='), '='),
    (keysym::ascii('9'), '9'),
    (keysym::ascii('7'), '7'),
    (keysym::ascii('-'), '-'),
    (keysym::ascii('8'), '8'),
    (keysym::ascii('0'), '0'),
    (keysym::ascii(']'), ']'),
    (keysym::ascii('o'), 'o'),
    (keysym::ascii('u'), 'u'),
    (keysym::ascii('['), '['),
    (keysym::ascii('i'), 'i'),
    (keysym::ascii('p'), 'p'),
    (keysym::ascii('l'), 'l'),
    (keysym::ascii('j'), 'j'),
    (keysym::ascii('\''), '\''),
    (keysym::ascii('k'), 'k'),
    (keysym::ascii(';'), ';'),
    (keysym::ascii('\\'), '\\'),
    (keysym::ascii(','), ','),
    (keysym::ascii('/'), '/'),
    (keysym::ascii('n'), 'n'),
    (keysym::ascii('m'), 'm'),
    (keysym::ascii('.'), '.'),
    (keysym::ascii('`'), '`'),
    (keysym::ascii(' '), ' '),
    (keysym::RETURN, '\n'),
    (keysym::TAB, '\t'),
    (keysym::BACKSPACE, '\x08'),
    (keysym::ESCAPE, '\x1b'),
];

/// Looks up the keysym that a macOS keycode produces, if it has one.
///
/// Returns `None` for keycodes outside the US ANSI table and for the Fn key,
/// which has no Linux equivalent.
pub(crate) fn linux_keysym_for_keycode(keycode: u16) -> Option<i32> {
    if let Some((_, keysym)) = NAMED.iter().find(|(code, _)| *code == keycode) {
        return Some(*keysym);
    }
    if let Some((_, keysym)) = FUNCTION.iter().find(|(code, _)| *code == keycode) {
        return Some(*keysym);
    }
    PLAIN.iter().find(|(_, code)| *code == keycode).map(|(character, _)| keysym::ascii(*character)).or_else(
        || {
            SHIFTED
                .iter()
                .find(|(_, base)| plain_keycode(*base) == Some(keycode))
                .map(|(_, base)| keysym::ascii(*base))
        },
    )
}

fn plain_keycode(character: char) -> Option<u16> {
    PLAIN.iter().find(|(candidate, _)| *candidate == character).map(|(_, keycode)| *keycode)
}

/// Returns the printable character a keysym produces, if it is in the table.
pub(crate) fn char_for_keysym(keysym: i32) -> Option<char> {
    KEYSYM_TO_CHAR.iter().find(|(code, _)| *code == keysym).map(|(_, ch)| *ch)
}

/// The Linux Shift modifier keysym, used when typing a shifted character.
pub(crate) const SHIFT_KEYSYM: i32 = keysym::SHIFT_L;

/// The Linux modifier a macOS modifier keycode produces.
pub(crate) fn modifier_for_keycode(keycode: u16) -> Option<Modifier> {
    match keycode {
        0x37 => Some(Modifier::Super),   // Command
        0x3B => Some(Modifier::Control), // Control
        0x3A => Some(Modifier::Alt),     // Option
        0x38 => Some(Modifier::Shift),
        _ => None, // Fn (0x3F) has no Linux equivalent
    }
}

/// The keycode and shift flag that produce `character`, for typing it as a
/// single keystroke. Returns `None` when the character has no key on the US
/// ANSI layout.
pub(crate) fn stroke_for_character(character: char) -> Option<(u16, bool)> {
    // Unshifted character on the US layout.
    if let Some(keycode) = plain_keycode(character) {
        return Some((keycode, false));
    }
    // Uppercase letter: the lowercase key with Shift.
    if character.is_ascii_uppercase() {
        return plain_keycode(character.to_ascii_lowercase()).map(|keycode| (keycode, true));
    }
    // Shifted symbol such as '!' or '?': its base key with Shift.
    SHIFTED
        .iter()
        .find(|(shifted, _)| *shifted == character)
        .and_then(|(_, base)| plain_keycode(*base).map(|keycode| (keycode, true)))
}

/// Turns a [`Key`] into its keysym, if it has one.
pub(crate) fn keysym_for_key(key: Key) -> Option<i32> {
    match key {
        Key::Char(character) => {
            let lower = character.to_ascii_lowercase();
            plain_keycode(lower).and_then(linux_keysym_for_keycode)
        }
        Key::Named(named) => {
            let keycode = match named {
                NamedKey::Return => 0x24,
                NamedKey::Tab => 0x30,
                NamedKey::Space => 0x31,
                NamedKey::Delete => 0x33,
                NamedKey::ForwardDelete => 0x75,
                NamedKey::Escape => 0x35,
                NamedKey::Left => 0x7B,
                NamedKey::Right => 0x7C,
                NamedKey::Up => 0x7E,
                NamedKey::Down => 0x7D,
                NamedKey::Home => 0x73,
                NamedKey::End => 0x77,
                NamedKey::PageUp => 0x74,
                NamedKey::PageDown => 0x79,
                NamedKey::F(number) => function_keycode_for_f(number)?,
            };
            linux_keysym_for_keycode(keycode)
        }
    }
}

fn function_keycode_for_f(number: u8) -> Option<u16> {
    const FUNCTION_KEYS: [u16; 20] = [
        0x7A, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6D, 0x67, 0x6F, 0x69, 0x6B, 0x71, 0x6A, 0x40,
        0x4F, 0x50, 0x5A,
    ];
    FUNCTION_KEYS.get(usize::from(number).checked_sub(1)?).copied()
}

/// The modifier parts of [`Modifiers`] as (Linux keycode, single-modifier set), in
/// press order, with the Fn key dropped because it has no Linux equivalent.
pub(crate) fn modifier_parts(modifiers: Modifiers) -> Vec<(u16, Modifiers)> {
    let none = Modifiers::default();
    [
        (modifiers.control, 0x3B, Modifiers { control: true, ..none }),
        (modifiers.option, 0x3A, Modifiers { option: true, ..none }),
        (modifiers.shift, 0x38, Modifiers { shift: true, ..none }),
        (modifiers.command, 0x37, Modifiers { command: true, ..none }),
        // Fn (0x3F) is omitted: it has no Linux key and reporting it would confuse
        // the model, which cannot reach a Linux function key this way either.
    ]
    .into_iter()
    .filter_map(|(is_set, keycode, single)| is_set.then_some((keycode, single)))
    .collect()
}

/// The Linux modifier keysyms for the set modifiers, in press order, with Fn
/// dropped because it has no Linux key.
pub(crate) fn modifier_keysyms(modifiers: Modifiers) -> Vec<i32> {
    [
        (modifiers.control, keysym::CONTROL_L),
        (modifiers.option, keysym::ALT_L),
        (modifiers.shift, keysym::SHIFT_L),
        (modifiers.command, keysym::SUPER_L),
        // Fn (0x3F) is omitted: it has no Linux key.
    ]
    .into_iter()
    .filter_map(|(is_set, keysym)| is_set.then_some(keysym))
    .collect()
}

/// The Linux input event code a macOS keycode produces, for `/dev/uinput`.
pub(crate) fn linux_event_code_for_keycode(keycode: u16) -> Option<u16> {
    // Named keys.
    const NAMED_CODES: &[(u16, u16)] = &[
        (0x24, 28),  // Return
        (0x30, 15),  // Tab
        (0x31, 57),  // Space
        (0x33, 111), // Delete
        (0x75, 111), // Forward delete
        (0x35, 1),   // Escape
        (0x7B, 105), // Left
        (0x7C, 106), // Right
        (0x7D, 108), // Down
        (0x7E, 103), // Up
        (0x73, 102), // Home
        (0x77, 107), // End
        (0x74, 104), // Page up
        (0x79, 110), // Page down
    ];
    if let Some((_, code)) = NAMED_CODES.iter().find(|(c, _)| *c == keycode) {
        return Some(*code);
    }
    // Printable keys on the US ANSI layout, macOS keycode → Linux input event code.
    const PRINTABLE_CODES: &[(u16, u16)] = &[
        (0x00, 30), // a
        (0x01, 31), // s
        (0x02, 32), // d
        (0x03, 33), // f
        (0x04, 35), // h
        (0x05, 34), // g
        (0x06, 44), // z
        (0x07, 45), // x
        (0x08, 46), // c
        (0x09, 47), // v
        (0x0B, 48), // b
        (0x0C, 16), // q
        (0x0D, 17), // w
        (0x0E, 18), // e
        (0x0F, 19), // r
        (0x10, 21), // y
        (0x11, 20), // t
        (0x12, 2),  // 1
        (0x13, 3),  // 2
        (0x14, 4),  // 3
        (0x15, 5),  // 4
        (0x16, 7),  // 6
        (0x17, 6),  // 5
        (0x18, 13), // =
        (0x19, 10), // 9
        (0x1A, 8),  // 7
        (0x1B, 12), // -
        (0x1C, 9),  // 8
        (0x1D, 11), // 0
        (0x1E, 27), // ]
        (0x1F, 24), // o
        (0x20, 22), // u
        (0x21, 26), // [
        (0x22, 23), // i
        (0x23, 25), // p
        (0x25, 38), // l
        (0x26, 36), // j
        (0x27, 40), // '
        (0x28, 37), // k
        (0x29, 39), // ;
        (0x2A, 43), // \
        (0x2B, 51), // ,
        (0x2C, 53), // /
        (0x2D, 49), // n
        (0x2E, 50), // m
        (0x2F, 52), // .
        (0x32, 41), // `
    ];
    PRINTABLE_CODES.iter().find(|(c, _)| *c == keycode).map(|(_, code)| *code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_named_key_in_the_command_language_maps() {
        // Codes from osd_input's keymap: 0x24 return, 0x30 tab, 0x31 space, 0x33 delete,
        // 0x35 escape, 0x73 home, 0x74 page_up, 0x75 forward_delete, 0x77 end, 0x79 page_down,
        // 0x7B left, 0x7C right, 0x7D down, 0x7E up.
        for code in [0x24u16, 0x30, 0x31, 0x33, 0x35, 0x73, 0x74, 0x75, 0x77, 0x79, 0x7B, 0x7C, 0x7D, 0x7E] {
            assert!(linux_keysym_for_keycode(code).is_some(), "keycode 0x{code:x} did not map");
        }
    }

    #[test]
    fn printable_ascii_maps_through_the_keysym_table() {
        for (code, ch) in [(0x00u16, 'a'), (0x12, '1'), (0x31, ' '), (0x18, '='), (0x2B, ',')] {
            assert_eq!(
                char_for_keysym(linux_keysym_for_keycode(code).expect("linux keysym should exist")),
                Some(ch)
            );
        }
    }

    #[test]
    fn modifiers_map_to_their_linux_modifiers() {
        assert_eq!(modifier_for_keycode(0x37), Some(Modifier::Super)); // cmd
        assert_eq!(modifier_for_keycode(0x3B), Some(Modifier::Control)); // ctrl
        assert_eq!(modifier_for_keycode(0x3A), Some(Modifier::Alt)); // opt
        assert_eq!(modifier_for_keycode(0x38), Some(Modifier::Shift));
        assert_eq!(modifier_for_keycode(0x3F), None); // fn has no Linux equivalent
    }

    #[test]
    fn an_unmapped_character_reports_instead_of_guessing() {
        assert!(linux_keysym_for_keycode(0x66).is_none()); // not a US ANSI keycode
    }

    #[test]
    fn fn_keycode_has_no_modifier() {
        assert_eq!(modifier_for_keycode(0x3F), None);
        assert!(modifier_parts(Modifiers { function: true, ..Modifiers::default() }).is_empty());
    }

    #[test]
    fn keysym_for_key_handles_named_keys() {
        use osd_command::Key as K;
        use osd_command::NamedKey as N;
        assert_eq!(keysym_for_key(K::Named(N::Return)), Some(keysym::RETURN));
        assert_eq!(keysym_for_key(K::Named(N::F(1))), Some(keysym::function(1)));
        assert_eq!(keysym_for_key(K::Char('a')), Some(keysym::ascii('a')));
    }

    #[test]
    fn stroke_for_character_handles_shift() {
        use super::stroke_for_character;
        assert_eq!(stroke_for_character('a'), Some((0x00, false)));
        assert_eq!(stroke_for_character('A'), Some((0x00, true)));
        assert_eq!(stroke_for_character('!'), Some((0x12, true)));
        assert_eq!(stroke_for_character('1'), Some((0x12, false)));
        assert_eq!(stroke_for_character('é'), None);
    }
}
