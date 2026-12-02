//! SendInput 注入：协议 InputEvent → Windows 输入事件
//!
//! 鼠标使用归一化绝对坐标，键盘使用 Windows 扫描码并兼容旧版 VK 消息。

use anyhow::{bail, Result};
use proto::InputEvent;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, SendInput, MAPVK_VSC_TO_VK_EX, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE,
    KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, VK_PAUSE,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_WHEEL, MOUSEINPUT, VIRTUAL_KEY,
};

const EXTRA_INFO: usize = 0;

fn mouse_input(mi: MOUSEINPUT) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi },
    }
}

/// The low word remains a VK for receivers that predate scan-code forwarding.
pub fn wire_keycode(scan: u32) -> Option<u32> {
    let scan = u16::try_from(scan).ok()?;
    let vk = if scan == 0x45 {
        VK_PAUSE.0.into()
    } else {
        unsafe { MapVirtualKeyW(scan.into(), MAPVK_VSC_TO_VK_EX) }
    };
    (vk != 0).then_some((u32::from(scan) << 16) | vk)
}

fn key_input(keycode: u32, up: bool) -> INPUT {
    let scan = (keycode >> 16) as u16;
    let mut vk = VIRTUAL_KEY(keycode as u16);
    let mut flags = if up { KEYEVENTF_KEYUP } else { Default::default() };
    if scan != 0 && vk != VK_PAUSE {
        vk = VIRTUAL_KEY(0);
        flags |= KEYEVENTF_SCANCODE;
        if scan >> 8 == 0xe0 {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan & 0xff,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: EXTRA_INFO,
            },
        },
    }
}

/// Releases only keys successfully pressed by this session, even on cancellation.
#[derive(Default)]
pub struct SessionInput {
    held_keys: Vec<u32>,
    held_buttons: [bool; 3],
}

impl SessionInput {
    pub fn apply(&mut self, event: &InputEvent) -> Result<()> {
        inject(event)?;
        match event {
            InputEvent::KeyDown { keycode } if !self.held_keys.contains(keycode) => self.held_keys.push(*keycode),
            InputEvent::KeyUp { keycode } => self.held_keys.retain(|key| key != keycode),
            InputEvent::MouseButtonDown { button } => self.held_buttons[(*button).min(2) as usize] = true,
            InputEvent::MouseButtonUp { button } => self.held_buttons[(*button).min(2) as usize] = false,
            _ => {}
        }
        Ok(())
    }
}

impl Drop for SessionInput {
    fn drop(&mut self) {
        for (button, held) in self.held_buttons.iter().enumerate() {
            if *held { let _ = inject(&InputEvent::MouseButtonUp { button: button as u8 }); }
        }
        for keycode in self.held_keys.drain(..).rev() {
            let _ = inject(&InputEvent::KeyUp { keycode });
        }
    }
}

pub fn inject(ev: &InputEvent) -> Result<()> {
    let inp = match ev {
        InputEvent::MouseMove { x, y } => mouse_input(MOUSEINPUT {
            dx: *x as i32,
            dy: *y as i32,
            mouseData: 0,
            dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
            time: 0,
            dwExtraInfo: EXTRA_INFO,
        }),
        InputEvent::MouseButtonDown { button } => mouse_input(mouse_down(*button, true)),
        InputEvent::MouseButtonUp { button } => mouse_input(mouse_down(*button, false)),
        InputEvent::MouseWheel { delta } => mouse_input(MOUSEINPUT {
            dx: 0,
            dy: 0,
            // wheel delta 以 120 为一格
            mouseData: ((delta.round() as i32 / 120).clamp(-3, 3) * 120) as i16 as u16 as u32,
            dwFlags: MOUSEEVENTF_WHEEL,
            time: 0,
            dwExtraInfo: EXTRA_INFO,
        }),
        InputEvent::KeyDown { keycode } => key_input(*keycode, false),
        InputEvent::KeyUp { keycode } => key_input(*keycode, true),
    };
    let sent = unsafe { SendInput(&[inp], std::mem::size_of::<INPUT>() as i32) };
    if sent != 1 {
        bail!("SendInput 失败: {sent}");
    }
    Ok(())
}

fn mouse_down(button: u8, down: bool) -> MOUSEINPUT {
    let flags = match (button, down) {
        (0, true) => MOUSEEVENTF_LEFTDOWN,
        (0, false) => MOUSEEVENTF_LEFTUP,
        (1, true) => MOUSEEVENTF_RIGHTDOWN,
        (1, false) => MOUSEEVENTF_RIGHTUP,
        (_, true) => MOUSEEVENTF_MIDDLEDOWN,
        (_, false) => MOUSEEVENTF_MIDDLEUP,
    };
    MOUSEINPUT {
        dx: 0,
        dy: 0,
        mouseData: 0,
        dwFlags: flags,
        time: 0,
        dwExtraInfo: EXTRA_INFO,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_input_preserves_extended_scans_and_legacy_virtual_keys() {
        for (scan, extended) in [(0x1d, false), (0xe01d, true), (0x1c, false), (0xe01c, true), (0xe04b, true)] {
            let code = wire_keycode(scan).unwrap();
            for up in [false, true] {
                let key = unsafe { key_input(code, up).Anonymous.ki };
                assert_eq!(key.wVk.0, 0);
                assert_eq!(key.wScan, scan as u16 & 0xff);
                assert!(key.dwFlags.contains(KEYEVENTF_SCANCODE));
                assert_eq!(key.dwFlags.contains(KEYEVENTF_EXTENDEDKEY), extended);
                assert_eq!(key.dwFlags.contains(KEYEVENTF_KEYUP), up);
            }
        }
        let legacy = unsafe { key_input(0x41, false).Anonymous.ki };
        assert_eq!(legacy.wVk.0, 0x41);
        assert!(!legacy.dwFlags.contains(KEYEVENTF_SCANCODE));
    }
}
