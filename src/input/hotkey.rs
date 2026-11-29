use crate::config::{HotkeyConfig, HotkeyModifiers, HotkeySpec};
use std::collections::HashSet;

pub const VK_LSHIFT: u16 = 0xA0;
pub const VK_RSHIFT: u16 = 0xA1;
pub const VK_LCONTROL: u16 = 0xA2;
pub const VK_RCONTROL: u16 = 0xA3;
pub const VK_LMENU: u16 = 0xA4;
pub const VK_RMENU: u16 = 0xA5;
pub const VK_LWIN: u16 = 0x5B;
pub const VK_RWIN: u16 = 0x5C;
pub const VK_CAPITAL: u16 = 0x14;
pub const VK_ESCAPE: u16 = 0x1B;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    SwitchSlot(u8),
    ToggleNext,
    EmergencyReset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyHookDecision {
    /// Normal key event, proceed with local pass-through or remote forwarding.
    PassThrough,
    /// Swallow this key completely (e.g. hotkey trigger key or CapsLock modifier).
    Swallow,
    /// Trigger an immediate device action and swallow the triggering key.
    Trigger(HotkeyAction),
    /// CapsLock was tapped quickly on its own without combining with any hotkey;
    /// swallow the raw UP and synthesize a clean CapsLock tap.
    SynthesizeCapsTap,
}

pub fn is_modifier_vk(vk: u16) -> bool {
    matches!(
        vk,
        VK_LSHIFT
            | VK_RSHIFT
            | VK_LCONTROL
            | VK_RCONTROL
            | VK_LMENU
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
            | VK_CAPITAL
            | 0x10
            | 0x11
            | 0x12
    )
}

/// Stateful keyboard hotkey detector with:
/// - Exact left/right modifier tracking (`Ctrl`, `Alt`, `Right Alt`, `Shift`, `Win`)
/// - Smart `CapsLock` layer (holding `CapsLock + 1/2` switches without flipping CapsLock LED;
///   tapping `CapsLock` alone still toggles CapsLock normally!)
/// - Swallowed key-up tracking so released hotkey keys never leak to local or remote apps
/// - Unconditional Emergency Reset (`Ctrl + Alt + Shift + Esc`)
#[derive(Debug, Default)]
pub struct HotkeyTracker {
    lctrl: bool,
    rctrl: bool,
    lalt: bool,
    ralt: bool,
    lshift: bool,
    rshift: bool,
    lwin: bool,
    rwin: bool,
    caps_held: bool,
    caps_used_as_modifier: bool,
    swallowed_vks: HashSet<u16>,
}

impl HotkeyTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn current_modifiers(&self) -> HotkeyModifiers {
        let ctrl = self.lctrl || self.rctrl;
        let alt = self.lalt || self.ralt;
        let shift = self.lshift || self.rshift;
        let win = self.lwin || self.rwin;
        HotkeyModifiers {
            ctrl,
            alt,
            shift,
            win,
            capslock: self.caps_held,
            right_alt_only: self.ralt && !self.lalt,
        }
    }

    pub fn reset_modifiers(&mut self) {
        self.lctrl = false;
        self.rctrl = false;
        self.lalt = false;
        self.ralt = false;
        self.lshift = false;
        self.rshift = false;
        self.lwin = false;
        self.rwin = false;
        self.caps_held = false;
        self.caps_used_as_modifier = false;
        self.swallowed_vks.clear();
    }

    fn matches_spec(&self, spec: &HotkeySpec, vk: u16) -> bool {
        if !spec.enabled || spec.vk_code == 0 || spec.vk_code != vk {
            return false;
        }
        let m = &spec.modifiers;
        let ctrl = self.lctrl || self.rctrl;
        let shift = self.lshift || self.rshift;
        let win = self.lwin || self.rwin;
        let alt_ok = if m.right_alt_only {
            self.ralt && !self.lalt
        } else {
            (self.lalt || self.ralt) == m.alt
        };

        ctrl == m.ctrl
            && alt_ok
            && shift == m.shift
            && win == m.win
            && self.caps_held == m.capslock
    }

    pub fn on_key(&mut self, vk: u16, is_down: bool, cfg: &HotkeyConfig) -> KeyHookDecision {
        // Track physical modifier states
        match vk {
            VK_LCONTROL => self.lctrl = is_down,
            VK_RCONTROL => self.rctrl = is_down,
            VK_LMENU => self.lalt = is_down,
            VK_RMENU => self.ralt = is_down,
            VK_LSHIFT => self.lshift = is_down,
            VK_RSHIFT => self.rshift = is_down,
            VK_LWIN => self.lwin = is_down,
            VK_RWIN => self.rwin = is_down,
            VK_CAPITAL => {
                if cfg.uses_capslock_layer() {
                    if is_down {
                        if !self.caps_held {
                            self.caps_held = true;
                            self.caps_used_as_modifier = false;
                        }
                        return KeyHookDecision::Swallow;
                    } else {
                        let was_held = self.caps_held;
                        let used = self.caps_used_as_modifier;
                        self.caps_held = false;
                        self.caps_used_as_modifier = false;
                        if was_held && !used {
                            return KeyHookDecision::SynthesizeCapsTap;
                        }
                        return KeyHookDecision::Swallow;
                    }
                } else {
                    self.caps_held = is_down;
                }
            }
            _ => {}
        }

        // If this key's DOWN was swallowed as a hotkey trigger, swallow its UP too
        if !is_down {
            if self.swallowed_vks.remove(&vk) {
                return KeyHookDecision::Swallow;
            }
            return KeyHookDecision::PassThrough;
        }

        // Unconditional Emergency Reset: Ctrl + Alt + Shift + Esc
        if vk == VK_ESCAPE
            && (self.lctrl || self.rctrl)
            && (self.lalt || self.ralt)
            && (self.lshift || self.rshift)
        {
            self.swallowed_vks.insert(vk);
            return KeyHookDecision::Trigger(HotkeyAction::EmergencyReset);
        }

        // Check slot 1..=4 hotkeys
        for (idx, spec) in cfg.slot_hotkeys.iter().enumerate() {
            if self.matches_spec(spec, vk) {
                if self.caps_held && spec.modifiers.capslock {
                    self.caps_used_as_modifier = true;
                }
                self.swallowed_vks.insert(vk);
                return KeyHookDecision::Trigger(HotkeyAction::SwitchSlot((idx + 1) as u8));
            }
        }

        // Check quick toggle hotkey
        if self.matches_spec(&cfg.toggle_hotkey, vk) {
            if self.caps_held && cfg.toggle_hotkey.modifiers.capslock {
                self.caps_used_as_modifier = true;
            }
            self.swallowed_vks.insert(vk);
            return KeyHookDecision::Trigger(HotkeyAction::ToggleNext);
        }

        KeyHookDecision::PassThrough
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ctrl_alt_1_2_and_swallow_up() {
        let cfg = HotkeyConfig::preset_ctrl_alt();
        let mut t = HotkeyTracker::new();

        assert_eq!(t.on_key(VK_LCONTROL, true, &cfg), KeyHookDecision::PassThrough);
        assert_eq!(t.on_key(VK_LMENU, true, &cfg), KeyHookDecision::PassThrough);
        assert_eq!(
            t.on_key(0x31, true, &cfg),
            KeyHookDecision::Trigger(HotkeyAction::SwitchSlot(1))
        );
        // Key up of '1' must be swallowed cleanly
        assert_eq!(t.on_key(0x31, false, &cfg), KeyHookDecision::Swallow);
        // Subsequent '2' while still holding Ctrl+Alt switches to slot 2
        assert_eq!(
            t.on_key(0x32, true, &cfg),
            KeyHookDecision::Trigger(HotkeyAction::SwitchSlot(2))
        );
        assert_eq!(t.on_key(0x32, false, &cfg), KeyHookDecision::Swallow);
        assert_eq!(t.on_key(VK_LMENU, false, &cfg), KeyHookDecision::PassThrough);
        assert_eq!(t.on_key(VK_LCONTROL, false, &cfg), KeyHookDecision::PassThrough);
    }

    #[test]
    fn test_smart_capslock_layer_tap_vs_chord() {
        let cfg = HotkeyConfig::preset_capslock();
        let mut t = HotkeyTracker::new();

        // Case 1: Hold CapsLock + press '2' -> switches slot 2 WITHOUT toggling CapsLock LED
        assert_eq!(t.on_key(VK_CAPITAL, true, &cfg), KeyHookDecision::Swallow);
        assert_eq!(
            t.on_key(0x32, true, &cfg),
            KeyHookDecision::Trigger(HotkeyAction::SwitchSlot(2))
        );
        assert_eq!(t.on_key(0x32, false, &cfg), KeyHookDecision::Swallow);
        assert_eq!(t.on_key(VK_CAPITAL, false, &cfg), KeyHookDecision::Swallow);

        // Case 2: Quick solo tap of CapsLock -> synthesizes normal CapsLock toggle!
        assert_eq!(t.on_key(VK_CAPITAL, true, &cfg), KeyHookDecision::Swallow);
        assert_eq!(
            t.on_key(VK_CAPITAL, false, &cfg),
            KeyHookDecision::SynthesizeCapsTap
        );
    }

    #[test]
    fn test_emergency_reset() {
        let cfg = HotkeyConfig::preset_ctrl_alt();
        let mut t = HotkeyTracker::new();
        t.on_key(VK_LCONTROL, true, &cfg);
        t.on_key(VK_LMENU, true, &cfg);
        t.on_key(VK_LSHIFT, true, &cfg);
        assert_eq!(
            t.on_key(VK_ESCAPE, true, &cfg),
            KeyHookDecision::Trigger(HotkeyAction::EmergencyReset)
        );
    }
}
