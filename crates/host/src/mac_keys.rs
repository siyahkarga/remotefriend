//! Which key a character is on the Mac's keyboard layout, and whether a viewer's character is
//! pressed as that key or typed as text. Plain logic; reading the layout is in mac.rs.
//!
//! macOS lets only the main thread ask for the keyboard layout: enigo asks from whatever
//! thread types, and macOS then ends the whole app (0.15.7 and older crashed at the first
//! letter a viewer typed). So letters never go through enigo's layout lookup.

use std::collections::HashMap;
use std::sync::Arc;

/// A key and what must be held with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stroke {
    pub code: u16,
    pub shift: bool,
    pub option: bool,
}

/// Characters the keyboard layout types with one key.
#[derive(Clone, Debug, Default)]
pub(crate) struct Layout(HashMap<char, Stroke>);

/// Keys of the number pad: the same characters are on the main keys.
const KEYPAD: std::ops::RangeInclusive<u16> = 65..=92;

impl Layout {
    /// `types(code, shift, option)`: the character this key types, None for nothing, several
    /// characters or a dead key (´ ^ ¨ wait for the next letter, so they are typed as text).
    pub(crate) fn read(mut types: impl FnMut(u16, bool, bool) -> Option<char>) -> Self {
        let mut map = HashMap::new();
        for (shift, option) in [(false, false), (true, false), (false, true), (true, true)] {
            for code in (0..128u16).filter(|c| !KEYPAD.contains(c)) {
                if let Some(c) = types(code, shift, option).filter(|c| !c.is_control()) {
                    // The simplest way to type it wins.
                    map.entry(c).or_insert(Stroke { code, shift, option });
                }
            }
        }
        Layout(map)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn get(&self, c: char) -> Option<Stroke> {
        self.0.get(&c).copied()
    }
}

/// The key a character has on a US keyboard, for shortcuts while the layout isn't known.
fn us_key(c: char) -> Option<u16> {
    const KEYS: &[(char, u16)] = &[
        ('a', 0), ('s', 1), ('d', 2), ('f', 3), ('h', 4), ('g', 5), ('z', 6), ('x', 7), ('c', 8), ('v', 9), ('b', 11),
        ('q', 12), ('w', 13), ('e', 14), ('r', 15), ('y', 16), ('t', 17), ('1', 18), ('2', 19), ('3', 20), ('4', 21),
        ('6', 22), ('5', 23), ('=', 24), ('9', 25), ('7', 26), ('-', 27), ('8', 28), ('0', 29), (']', 30), ('o', 31),
        ('u', 32), ('[', 33), ('i', 34), ('p', 35), ('l', 37), ('j', 38), ('\'', 39), ('k', 40), (';', 41), ('\\', 42),
        (',', 43), ('/', 44), ('n', 45), ('m', 46), ('.', 47), (' ', 49), ('`', 50),
    ];
    KEYS.iter().find(|(k, _)| *k == c).map(|(_, code)| *code)
}

/// Modifier keys the viewer holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Mods {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
}

/// What to do for a character.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Act {
    Press(u16),
    Release(u16),
    /// Insert the character itself, whatever the layout has.
    Type(char),
    Nothing,
}

/// The viewer's keyboard as this Mac sees it.
#[derive(Default)]
pub(crate) struct Typist {
    pub mods: Mods,
    /// Characters held down as keys, so each release lets go of the key that was pressed.
    down: HashMap<char, u16>,
}

impl Typist {
    pub(crate) fn char_key(&mut self, c: char, down: bool, layout: Option<&Arc<Layout>>) -> Act {
        if !down {
            return self.down.remove(&c).map_or(Act::Nothing, Act::Release);
        }
        match self.key_for(c, layout.map(|l| &**l)) {
            Some(code) => {
                self.down.insert(c, code);
                Act::Press(code)
            }
            None if self.mods.ctrl || self.mods.meta => Act::Nothing, // a shortcut this keyboard doesn't have
            None => Act::Type(c),
        }
    }

    fn key_for(&self, c: char, layout: Option<&Layout>) -> Option<u16> {
        let m = self.mods;
        let lower = {
            let mut l = c.to_lowercase();
            match (l.next(), l.next()) {
                (Some(l), None) => l,
                _ => c,
            }
        };
        if m.ctrl || m.meta || m.alt {
            // A shortcut (Cmd+C, Ctrl+Shift+T): the key with that letter, held modifiers as they are.
            return match layout {
                Some(l) => l.get(lower).or_else(|| l.get(c)).filter(|s| !s.option || m.alt).map(|s| s.code),
                None if m.ctrl || m.meta => us_key(lower),
                None => None,
            };
        }
        // Typing: a real key press only if it gives exactly this character with what is held.
        // The viewer's keyboard may need Shift for a character that this one has without it.
        layout?.get(c).filter(|s| !s.option && s.shift == m.shift).map(|s| s.code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small German-like layout: Y and Z swapped, "/" on Shift+7, "@" on Option+L, "^" dead.
    fn german() -> Arc<Layout> {
        Arc::new(Layout::read(|code, shift, option| match (code, shift, option) {
            (0, false, false) => Some('a'),
            (0, true, false) => Some('A'),
            (6, false, false) => Some('y'),
            (16, false, false) => Some('z'),
            (16, true, false) => Some('Z'),
            (26, false, false) => Some('7'),
            (26, true, false) => Some('/'),
            (37, false, false) => Some('l'),
            (37, false, true) => Some('@'),
            (49, _, false) => Some(' '),
            (89, false, false) => Some('7'), // number pad
            (36, false, false) => Some('\r'),
            _ => None,
        }))
    }

    fn with(mods: Mods) -> Typist {
        Typist { mods, ..Default::default() }
    }

    #[test]
    fn letters_are_the_keys_of_this_layout() {
        let l = german();
        assert!(!l.is_empty());
        let mut t = Typist::default();
        assert_eq!(t.char_key('z', true, Some(&l)), Act::Press(16));
        assert_eq!(t.char_key('z', false, Some(&l)), Act::Release(16));
        assert_eq!(t.char_key('z', false, Some(&l)), Act::Nothing);
        // The main 7, not the number pad's.
        assert_eq!(t.char_key('7', true, Some(&l)), Act::Press(26));
        let mut t = with(Mods { shift: true, ..Default::default() });
        assert_eq!(t.char_key('Z', true, Some(&l)), Act::Press(16));
        // Shift let go first: the same key is released.
        t.mods.shift = false;
        assert_eq!(t.char_key('Z', false, Some(&l)), Act::Release(16));
    }

    #[test]
    fn characters_this_layout_types_differently_become_text() {
        let l = german();
        // A US viewer types "/" without Shift; here that key would give 7.
        assert_eq!(Typist::default().char_key('/', true, Some(&l)), Act::Type('/'));
        // Not on the keyboard at all: enigo pressed "a" for these.
        assert_eq!(Typist::default().char_key('ş', true, Some(&l)), Act::Type('ş'));
        assert_eq!(Typist::default().char_key('@', true, Some(&l)), Act::Type('@'));
        // Caps Lock on the viewer's side: "A" without Shift.
        assert_eq!(Typist::default().char_key('A', true, Some(&l)), Act::Type('A'));
        // Nothing stays pressed for typed characters.
        let mut t = Typist::default();
        t.char_key('ş', true, Some(&l));
        assert_eq!(t.char_key('ş', false, Some(&l)), Act::Nothing);
    }

    #[test]
    fn shortcuts_press_the_letter_key() {
        let l = german();
        let cmd = Mods { meta: true, ..Default::default() };
        assert_eq!(with(cmd).char_key('z', true, Some(&l)), Act::Press(16));
        // Browsers send the capital letter while Shift is held.
        assert_eq!(with(Mods { shift: true, ..cmd }).char_key('Z', true, Some(&l)), Act::Press(16));
        assert_eq!(with(cmd).char_key('ş', true, Some(&l)), Act::Nothing);
        assert_eq!(with(Mods { alt: true, ..Default::default() }).char_key('l', true, Some(&l)), Act::Press(37));
    }

    #[test]
    fn without_a_layout_typing_is_text_and_shortcuts_use_the_us_keys() {
        assert_eq!(Typist::default().char_key('a', true, None), Act::Type('a'));
        let mut t = with(Mods { meta: true, ..Default::default() });
        assert_eq!(t.char_key('c', true, None), Act::Press(8));
        assert_eq!(t.char_key('c', false, None), Act::Release(8));
    }
}
