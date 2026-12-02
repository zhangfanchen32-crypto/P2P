use anyhow::{ensure, Result};
use tao::{event_loop::EventLoopProxy, platform::windows::WindowExtWindows, window::Window};
use windows::{
    core::{w, HSTRING, PCWSTR},
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        UI::{
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                AppendMenuW, CreateMenu, CreatePopupMenu, DestroyMenu, DrawMenuBar, EnableMenuItem,
                GetWindowRect, IsWindow, ModifyMenuW, SetMenu, TrackPopupMenu, HMENU, MF_BYCOMMAND,
                MF_ENABLED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, TPM_NONOTIFY,
                TPM_RETURNCMD, WM_COMMAND,
            },
        },
    },
};

use super::LaEvent;

#[derive(Clone, Copy, Debug)]
pub(super) enum Action {
    Fullscreen = 4101,
    SendFile = 4102,
    Disconnect = 4103,
}

impl Action {
    fn from_id(id: usize) -> Option<Self> {
        match id {
            4101 => Some(Self::Fullscreen),
            4102 => Some(Self::SendFile),
            4103 => Some(Self::Disconnect),
            _ => None,
        }
    }
}

const STATUS_START: usize = 4120;
const STATUS_ROWS: usize = 6;

struct OwnedMenu(HMENU);

impl Drop for OwnedMenu {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyMenu(self.0);
        }
    }
}

pub(super) struct SessionCenter {
    window: HWND,
    root: OwnedMenu,
    popup: HMENU,
    attached: bool,
    // The subclass only dereferences this pointer on the UI thread.
    _proxy: Box<EventLoopProxy<LaEvent>>,
    last_state: Option<(bool, bool, String)>,
}

impl SessionCenter {
    pub fn new(window: &Window, proxy: EventLoopProxy<LaEvent>) -> Result<Self> {
        unsafe {
            let window = HWND(window.hwnd() as _);
            let root = OwnedMenu(CreateMenu()?);
            let popup = OwnedMenu(CreatePopupMenu()?);
            for (action, label) in [
                (Action::Fullscreen, w!("切换全屏\tCtrl+Alt+Enter")),
                (Action::SendFile, w!("发送文件…")),
                (Action::Disconnect, w!("断开会话")),
            ] {
                AppendMenuW(popup.0, MF_STRING, action as usize, label)?;
            }
            AppendMenuW(popup.0, MF_SEPARATOR, 0, PCWSTR::null())?;
            for row in 0..STATUS_ROWS {
                AppendMenuW(popup.0, MF_STRING | MF_GRAYED, STATUS_START + row, w!("—"))?;
            }
            AppendMenuW(
                popup.0,
                MF_GRAYED | MF_STRING,
                STATUS_START + STATUS_ROWS,
                w!("Ctrl+Alt+Home 打开控制中心"),
            )?;
            AppendMenuW(root.0, MF_POPUP, popup.0 .0 as usize, w!("控制中心(&C)"))?;
            let popup_handle = popup.0;
            // The root menu now owns the submenu.
            std::mem::forget(popup);
            let proxy = Box::new(proxy);
            ensure!(
                SetWindowSubclass(
                    window,
                    Some(on_message),
                    1,
                    std::ptr::from_ref(&*proxy) as usize
                )
                .as_bool(),
                "无法初始化会话菜单"
            );
            let mut center = Self {
                window,
                root,
                popup: popup_handle,
                attached: false,
                _proxy: proxy,
                last_state: None,
            };
            center.set_attached(true)?;
            Ok(center)
        }
    }

    fn set_attached(&mut self, attached: bool) -> Result<()> {
        if attached != self.attached {
            let menu = if attached {
                self.root.0
            } else {
                HMENU::default()
            };
            unsafe {
                SetMenu(self.window, menu)?;
            }
            self.attached = attached;
            unsafe {
                DrawMenuBar(self.window)?;
            }
        }
        Ok(())
    }

    pub fn update(&mut self, fullscreen: bool, file_enabled: bool, details: String) -> Result<()> {
        let state = (fullscreen, file_enabled, details);
        if self.last_state.as_ref() == Some(&state) {
            return Ok(());
        }
        self.set_attached(!fullscreen)?;
        unsafe {
            let fs_label = if fullscreen {
                w!("退出全屏\tCtrl+Alt+Enter")
            } else {
                w!("进入全屏\tCtrl+Alt+Enter")
            };
            ModifyMenuW(
                self.popup,
                Action::Fullscreen as u32,
                MF_BYCOMMAND | MF_STRING,
                Action::Fullscreen as usize,
                fs_label,
            )?;
            let file_flags = if file_enabled { MF_ENABLED } else { MF_GRAYED };
            EnableMenuItem(
                self.popup,
                Action::SendFile as u32,
                MF_BYCOMMAND | file_flags,
            );
            let mut rows = state.2.lines().filter(|line| !line.is_empty());
            for row in 0..STATUS_ROWS {
                let label = HSTRING::from(rows.next().unwrap_or(" "));
                let id = STATUS_START + row;
                ModifyMenuW(
                    self.popup,
                    id as u32,
                    MF_BYCOMMAND | MF_STRING | MF_GRAYED,
                    id,
                    &label,
                )?;
            }
        }
        self.last_state = Some(state);
        Ok(())
    }

    pub fn open(&self) -> Option<Action> {
        unsafe {
            let mut rect = RECT::default();
            GetWindowRect(self.window, &mut rect).ok()?;
            let selected = TrackPopupMenu(
                self.popup,
                TPM_RETURNCMD | TPM_NONOTIFY,
                rect.left + 12,
                rect.top + 40,
                0,
                self.window,
                None,
            );
            Action::from_id(selected.0 as usize)
        }
    }
}

impl Drop for SessionCenter {
    fn drop(&mut self) {
        unsafe {
            if IsWindow(self.window).as_bool() {
                RemoveWindowSubclass(self.window, Some(on_message), 1);
                if self.attached {
                    let _ = SetMenu(self.window, HMENU::default());
                }
            }
        }
    }
}

unsafe extern "system" fn on_message(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    reference: usize,
) -> LRESULT {
    if message == WM_COMMAND && lparam.0 == 0 {
        if let Some(action) = Action::from_id(wparam.0) {
            let proxy = &*(reference as *const EventLoopProxy<LaEvent>);
            let _ = proxy.send_event(LaEvent::SessionAction(action));
            return LRESULT(0);
        }
    }
    DefSubclassProc(window, message, wparam, lparam)
}
