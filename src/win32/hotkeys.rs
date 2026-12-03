//! Zero-hook global hotkeys via Win32 `RegisterHotKey` (`MOD_NOREPEAT`).
//!
//! Avoids `WH_KEYBOARD_LL` completely: zero per-keystroke latency on 240Hz OLED, immune to
//! `LowLevelHooksTimeout` silent unhooks, and zero kernel anti-cheat friction.

use std::collections::{BTreeMap, HashMap};

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey, UnregisterHotKey,
    VK_DOWN, VK_ESCAPE, VK_LEFT, VK_OEM_1, VK_OEM_2, VK_OEM_3, VK_OEM_4, VK_OEM_5, VK_OEM_6,
    VK_OEM_7, VK_OEM_COMMA, VK_OEM_MINUS, VK_OEM_PERIOD, VK_OEM_PLUS, VK_RETURN, VK_RIGHT,
    VK_SPACE, VK_TAB, VK_UP,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ParsedChord {
    pub modifiers: u32,
    pub vk: u32,
}

#[derive(Default)]
pub struct HotkeyRegistry {
    registered: HashMap<i32, (String, String)>,
}

impl HotkeyRegistry {
    #[allow(clippy::not_unsafe_ptr_arg_deref)] // HWND is an opaque Win32 handle, not a Rust pointer.
    pub fn register_all(
        &mut self,
        hwnd: HWND,
        bindings: &BTreeMap<String, String>,
    ) -> (usize, Vec<String>) {
        self.unregister_all(hwnd);
        let mut errors = Vec::new();
        let mut next_id: i32 = 1;
        let mut seen: Vec<(ParsedChord, &str)> = Vec::new();

        for (chord, cmd) in bindings {
            let parsed = match parse_chord(chord) {
                Ok(p) => p,
                Err(err) => {
                    errors.push(format!("{chord}: {err}"));
                    continue;
                }
            };
            // Different spellings of one chord ("alt+=" and "alt++", "ctrl+alt+x" and
            // "alt+ctrl+x") would fail RegisterHotKey against SpaceWin's own registration.
            if let Some((_, first)) = seen.iter().find(|(p, _)| *p == parsed) {
                errors.push(format!(
                    "{chord} -> {cmd:?}: duplicate binding (same chord as {first}); ignored"
                ));
                continue;
            }
            seen.push((parsed, chord.as_str()));
            let ok = unsafe {
                RegisterHotKey(hwnd, next_id, parsed.modifiers | MOD_NOREPEAT, parsed.vk)
            };
            if ok != 0 {
                self.registered
                    .insert(next_id, (chord.clone(), cmd.clone()));
                next_id += 1;
            } else {
                errors.push(format!(
                    "{chord} -> {cmd:?}: RegisterHotKey failed (chord already taken by OS or another app)"
                ));
            }
        }
        (self.registered.len(), errors)
    }

    #[allow(clippy::not_unsafe_ptr_arg_deref)] // HWND is an opaque Win32 handle, not a Rust pointer.
    pub fn unregister_all(&mut self, hwnd: HWND) {
        for &id in self.registered.keys() {
            unsafe {
                let _ = UnregisterHotKey(hwnd, id);
            }
        }
        self.registered.clear();
    }

    #[must_use]
    pub fn command_for(&self, id: i32) -> Option<&str> {
        self.registered.get(&id).map(|(_, cmd)| cmd.as_str())
    }
}

pub fn parse_chord(raw: &str) -> Result<ParsedChord, String> {
    let mut modifiers: u32 = 0;
    let mut key_token: Option<String> = None;

    for part in raw.split('+').map(str::trim).filter(|s| !s.is_empty()) {
        match part.to_ascii_lowercase().as_str() {
            "alt" | "option" | "opt" => modifiers |= MOD_ALT,
            "shift" => modifiers |= MOD_SHIFT,
            "ctrl" | "control" => modifiers |= MOD_CONTROL,
            "win" | "super" | "cmd" | "meta" => modifiers |= MOD_WIN,
            other => {
                if key_token.is_some() {
                    return Err(format!("multiple non-modifier keys in chord {raw:?}"));
                }
                key_token = Some(other.to_owned());
            }
        }
    }

    // Handle chords ending in '+' like "alt++" gracefully.
    if key_token.is_none() && raw.trim().ends_with("++") {
        key_token = Some("+".to_owned());
    }

    if modifiers == 0 {
        return Err("hotkey chord must include at least one modifier (alt, ctrl, shift, or win)".into());
    }
    let key = key_token.ok_or_else(|| format!("missing key in chord {raw:?}"))?;
    let vk = parse_vk(&key)?;
    Ok(ParsedChord { modifiers, vk })
}

fn parse_vk(token: &str) -> Result<u32, String> {
    if token.len() == 1 {
        let ch = token.as_bytes()[0];
        if ch.is_ascii_alphabetic() {
            return Ok(u32::from(ch.to_ascii_uppercase()));
        }
        if ch.is_ascii_digit() {
            return Ok(u32::from(ch));
        }
    }
    let vk = match token {
        "space" => VK_SPACE as u32,
        "enter" | "return" => VK_RETURN as u32,
        "tab" => VK_TAB as u32,
        "esc" | "escape" => VK_ESCAPE as u32,
        "left" => VK_LEFT as u32,
        "up" => VK_UP as u32,
        "right" => VK_RIGHT as u32,
        "down" => VK_DOWN as u32,
        "-" | "minus" => VK_OEM_MINUS as u32,
        "=" | "+" | "equal" | "equals" | "plus" => VK_OEM_PLUS as u32,
        "/" | "slash" => VK_OEM_2 as u32,
        "`" | "grave" | "backtick" => VK_OEM_3 as u32,
        "[" | "lbracket" => VK_OEM_4 as u32,
        "\\" | "backslash" => VK_OEM_5 as u32,
        "]" | "rbracket" => VK_OEM_6 as u32,
        ";" | "semicolon" => VK_OEM_1 as u32,
        "'" | "quote" => VK_OEM_7 as u32,
        "," | "comma" => VK_OEM_COMMA as u32,
        "." | "period" => VK_OEM_PERIOD as u32,
        f if f.starts_with('f') && f.len() <= 3 => {
            let n: u32 = f[1..]
                .parse()
                .map_err(|_| format!("unknown key token {token:?}"))?;
            if (1..=24).contains(&n) {
                0x6F + n // VK_F1 = 0x70
            } else {
                return Err(format!("invalid function key {token:?}"));
            }
        }
        _ => return Err(format!("unknown key token {token:?}")),
    };
    Ok(vk)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_default_spaceman_chords() {
        let p = parse_chord("alt+shift+space").expect("alt+shift+space");
        assert_eq!(p.modifiers, MOD_ALT | MOD_SHIFT);
        assert_eq!(p.vk, VK_SPACE as u32);

        let slash = parse_chord("alt+/").expect("alt+/");
        assert_eq!(slash.vk, VK_OEM_2 as u32);

        let minus = parse_chord("alt+-").expect("alt+-");
        assert_eq!(minus.vk, VK_OEM_MINUS as u32);

        assert!(parse_chord("h").is_err());
    }
}
