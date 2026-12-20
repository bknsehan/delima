//! Key encoding: turns a GDK key press into the bytes a VT expects.
//!
//! Deliberately covers the classic xterm encodings (cursor keys, editing keys,
//! function keys, control characters, `Alt` as an `ESC` prefix). The kitty
//! keyboard protocol is not negotiated, so applications never see it announced.

use alacritty_terminal::term::TermMode;
use gtk::gdk::Key;

/// Bytes for one key press, or `None` when the key carries no terminal input.
///
/// `unicode` is the character the input method produced for this key, when it
/// produced one; `mode` supplies the application-cursor-key state.
#[must_use]
pub fn encode(
    key: Key,
    unicode: Option<char>,
    modifiers: Modifiers,
    mode: TermMode,
) -> Option<Vec<u8>> {
    let app_cursor = mode.contains(TermMode::APP_CURSOR);

    // Control combinations that produce a single control byte.
    if modifiers.ctrl && !modifiers.alt {
        if let Some(byte) = control_byte(key) {
            return Some(vec![byte]);
        }
    }

    if let Some(sequence) = special(key, app_cursor) {
        let mut bytes = Vec::with_capacity(sequence.len() + 1);
        if modifiers.alt {
            bytes.push(0x1b);
        }
        bytes.extend_from_slice(sequence.as_bytes());
        return Some(bytes);
    }

    let character = unicode.or_else(|| key.to_unicode())?;
    if modifiers.ctrl {
        // A control-modified printable that has no C0 mapping is not input.
        return None;
    }
    let mut bytes = Vec::with_capacity(4);
    if modifiers.alt {
        bytes.push(0x1b);
    }
    let mut buffer = [0u8; 4];
    bytes.extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
    Some(bytes)
}

/// The `C0` byte for `Ctrl`+key, when the combination has one.
fn control_byte(key: Key) -> Option<u8> {
    let name = key.to_unicode()?;
    match name {
        'a'..='z' => Some(name as u8 - b'a' + 1),
        'A'..='Z' => Some(name as u8 - b'A' + 1),
        '@' | ' ' | '2' => Some(0),
        '[' | '3' => Some(0x1b),
        '\\' | '4' => Some(0x1c),
        ']' | '5' => Some(0x1d),
        '^' | '6' => Some(0x1e),
        '_' | '7' | '/' => Some(0x1f),
        '?' | '8' => Some(0x7f),
        _ => None,
    }
}

fn special(key: Key, app_cursor: bool) -> Option<&'static str> {
    let sequence = match key {
        Key::Return | Key::KP_Enter | Key::ISO_Enter => "\r",
        Key::BackSpace => "\x7f",
        Key::Tab => "\t",
        Key::ISO_Left_Tab => "\x1b[Z",
        Key::Escape => "\x1b",
        Key::Up => return Some(if app_cursor { "\x1bOA" } else { "\x1b[A" }),
        Key::Down => return Some(if app_cursor { "\x1bOB" } else { "\x1b[B" }),
        Key::Right => return Some(if app_cursor { "\x1bOC" } else { "\x1b[C" }),
        Key::Left => return Some(if app_cursor { "\x1bOD" } else { "\x1b[D" }),
        Key::Home => return Some(if app_cursor { "\x1bOH" } else { "\x1b[H" }),
        Key::End => return Some(if app_cursor { "\x1bOF" } else { "\x1b[F" }),
        Key::Page_Up => "\x1b[5~",
        Key::Page_Down => "\x1b[6~",
        Key::Insert => "\x1b[2~",
        Key::Delete => "\x1b[3~",
        Key::F1 => "\x1bOP",
        Key::F2 => "\x1bOQ",
        Key::F3 => "\x1bOR",
        Key::F4 => "\x1bOS",
        Key::F5 => "\x1b[15~",
        Key::F6 => "\x1b[17~",
        Key::F7 => "\x1b[18~",
        Key::F8 => "\x1b[19~",
        Key::F9 => "\x1b[20~",
        Key::F10 => "\x1b[21~",
        Key::F11 => "\x1b[23~",
        Key::F12 => "\x1b[24~",
        _ => return None,
    };
    Some(sequence)
}

/// Modifier subset the encoder cares about.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Modifiers {
    /// Shift held.
    pub shift: bool,
    /// Ctrl held.
    pub ctrl: bool,
    /// Alt held.
    pub alt: bool,
}

impl Modifiers {
    /// Reads the GDK modifier state.
    #[must_use]
    pub fn from_gdk(state: gtk::gdk::ModifierType) -> Self {
        Self {
            shift: state.contains(gtk::gdk::ModifierType::SHIFT_MASK),
            ctrl: state.contains(gtk::gdk::ModifierType::CONTROL_MASK),
            alt: state.contains(gtk::gdk::ModifierType::ALT_MASK),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain() -> Modifiers {
        Modifiers::default()
    }

    fn encode_plain(key: Key) -> Option<Vec<u8>> {
        encode(key, None, plain(), TermMode::empty())
    }

    #[test]
    fn encodes_control_keys() {
        assert_eq!(encode_plain(Key::Return), Some(b"\r".to_vec()));
        assert_eq!(encode_plain(Key::BackSpace), Some(b"\x7f".to_vec()));
        assert_eq!(encode_plain(Key::Tab), Some(b"\t".to_vec()));
        assert_eq!(encode_plain(Key::Escape), Some(b"\x1b".to_vec()));
    }

    #[test]
    fn arrow_keys_follow_the_cursor_mode() {
        assert_eq!(encode_plain(Key::Up), Some(b"\x1b[A".to_vec()));
        assert_eq!(
            encode(Key::Up, None, plain(), TermMode::APP_CURSOR),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(encode_plain(Key::Left), Some(b"\x1b[D".to_vec()));
        assert_eq!(encode_plain(Key::Right), Some(b"\x1b[C".to_vec()));
        assert_eq!(encode_plain(Key::Down), Some(b"\x1b[B".to_vec()));
    }

    #[test]
    fn editing_and_function_keys() {
        assert_eq!(encode_plain(Key::Delete), Some(b"\x1b[3~".to_vec()));
        assert_eq!(encode_plain(Key::Page_Up), Some(b"\x1b[5~".to_vec()));
        assert_eq!(encode_plain(Key::F1), Some(b"\x1bOP".to_vec()));
        assert_eq!(encode_plain(Key::F5), Some(b"\x1b[15~".to_vec()));
        assert_eq!(encode_plain(Key::F12), Some(b"\x1b[24~".to_vec()));
    }

    #[test]
    fn ctrl_letters_become_control_bytes() {
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        assert_eq!(
            encode(Key::a, Some('a'), ctrl, TermMode::empty()),
            Some(vec![1])
        );
        assert_eq!(
            encode(Key::c, Some('c'), ctrl, TermMode::empty()),
            Some(vec![3])
        );
        assert_eq!(
            encode(Key::bracketleft, Some('['), ctrl, TermMode::empty()),
            Some(vec![0x1b])
        );
    }

    #[test]
    fn alt_prefixes_escape() {
        let alt = Modifiers {
            alt: true,
            ..Modifiers::default()
        };
        assert_eq!(
            encode(Key::x, Some('x'), alt, TermMode::empty()),
            Some(b"\x1bx".to_vec())
        );
        assert_eq!(
            encode(Key::Left, None, alt, TermMode::empty()),
            Some(b"\x1b\x1b[D".to_vec())
        );
    }

    #[test]
    fn printable_keys_pass_through_as_utf8() {
        assert_eq!(encode_plain(Key::a), Some(b"a".to_vec()));
        assert_eq!(
            encode(Key::eacute, Some('é'), plain(), TermMode::empty()),
            Some("é".as_bytes().to_vec())
        );
    }

    #[test]
    fn unhandled_keys_produce_no_input() {
        assert_eq!(encode_plain(Key::Shift_L), None);
        assert_eq!(encode_plain(Key::Control_L), None);
    }
}
