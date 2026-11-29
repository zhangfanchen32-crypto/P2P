//! SendInput 注入：协议 InputEvent → Windows 输入事件
//!
//! 鼠标用绝对坐标模式（0..65535 归一化），适配多分辨率；键盘走 VK 码。

use anyhow::{bail, Result};
use proto::InputEvent;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP,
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

fn key_input(vk: u32, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk as u16),
                wScan: 0, // TODO: 查表送扫描码，游戏场景需要
                dwFlags: if up { KEYEVENTF_KEYUP } else { Default::default() },
                time: 0,
                dwExtraInfo: EXTRA_INFO,
            },
        },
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
