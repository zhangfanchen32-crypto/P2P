use proto::InputEvent;
use tao::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};

/// All dimensions and Tao cursor positions are in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DesktopViewport {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl DesktopViewport {
    pub fn fit(window: (u32, u32), desktop: (u32, u32)) -> Option<Self> {
        let (w, h) = window;
        let (dw, dh) = desktop;
        if [w, h, dw, dh].contains(&0) {
            return None;
        }
        let scale = (f64::from(w) / f64::from(dw)).min(f64::from(h) / f64::from(dh));
        let width = ((f64::from(dw) * scale).round() as u32).clamp(1, w);
        let height = ((f64::from(dh) * scale).round() as u32).clamp(1, h);
        Some(Self {
            x: (w - width) / 2,
            y: (h - height) / 2,
            width,
            height,
        })
    }

    fn position(self, point: (f64, f64), clamp_drag: bool) -> Option<InputEvent> {
        let x = point.0 - f64::from(self.x);
        let y = point.1 - f64::from(self.y);
        if !clamp_drag
            && (x < 0.0 || y < 0.0 || x >= f64::from(self.width) || y >= f64::from(self.height))
        {
            return None;
        }
        let normalize = |v: f64, extent: u32| {
            ((v / f64::from((extent - 1).max(1))).clamp(0.0, 1.0) * 65535.0).round() as u16
        };
        Some(InputEvent::MouseMove {
            x: normalize(x, self.width),
            y: normalize(y, self.height),
        })
    }
}

#[derive(Default)]
pub struct DesktopPointer {
    cursor: Option<(f64, f64)>,
    buttons: u8,
}

impl DesktopPointer {
    pub fn translate(
        &mut self,
        event: &WindowEvent,
        view: Option<DesktopViewport>,
    ) -> [Option<InputEvent>; 3] {
        let mut result = [None, None, None];
        let position = |cursor: Option<(f64, f64)>, drag| view?.position(cursor?, drag);
        match event {
            WindowEvent::CursorMoved { position: p, .. } => {
                self.cursor = Some((p.x, p.y));
                result[0] = position(self.cursor, self.buttons != 0);
            }
            WindowEvent::CursorLeft { .. } => self.cursor = None,
            WindowEvent::MouseInput { state, button, .. } => {
                let button = match button {
                    MouseButton::Left => 0,
                    MouseButton::Right => 1,
                    MouseButton::Middle => 2,
                    _ => return result,
                };
                let mask = 1 << button;
                if *state == ElementState::Pressed {
                    if let Some(point) = position(self.cursor, false) {
                        result[0] = Some(point);
                        result[1] = Some(InputEvent::MouseButtonDown { button });
                        self.buttons |= mask;
                    }
                } else if self.buttons & mask != 0 {
                    self.buttons &= !mask;
                    result[0] = Some(InputEvent::MouseButtonUp { button });
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if let Some(point) = position(self.cursor, false) {
                    let delta = match delta {
                        MouseScrollDelta::LineDelta(_, y) => y * 120.0,
                        MouseScrollDelta::PixelDelta(p) => p.y as f32,
                        _ => return result,
                    };
                    result[0] = Some(point);
                    result[1] = Some(InputEvent::MouseWheel { delta });
                }
            }
            WindowEvent::Focused(false) => {
                for button in 0..3 {
                    if self.buttons & (1 << button) != 0 {
                        result[button as usize] = Some(InputEvent::MouseButtonUp { button });
                    }
                }
                *self = Self::default();
            }
            _ => {}
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(deprecated)]
    fn black_bars_ignore_clicks_and_allow_an_active_drag_to_end() {
        let device_id = unsafe { tao::event::DeviceId::dummy() };
        let modifiers = tao::keyboard::ModifiersState::empty();
        let button = |state| WindowEvent::MouseInput {
            device_id,
            state,
            button: MouseButton::Left,
            modifiers,
        };
        let view = DesktopViewport::fit((1000, 1000), (1920, 1080));
        let mut pointer = DesktopPointer::default();
        pointer.cursor = Some((50.0, 20.0));
        assert!(pointer
            .translate(&button(ElementState::Pressed), view)
            .iter()
            .all(Option::is_none));
        pointer.cursor = Some((500.0, 500.0));
        assert!(matches!(
            pointer.translate(&button(ElementState::Pressed), view)[1],
            Some(InputEvent::MouseButtonDown { button: 0 })
        ));
        pointer.cursor = Some((10.0, 10.0));
        assert!(matches!(
            pointer.translate(&button(ElementState::Released), view)[0],
            Some(InputEvent::MouseButtonUp { button: 0 })
        ));
        assert!(pointer
            .translate(&WindowEvent::Focused(false), view)
            .iter()
            .all(Option::is_none));
    }

    #[test]
    fn widescreen_and_portrait_fit_and_map_to_desktop_edges() {
        for (desktop, expected) in [
            ((1920, 1080), (0, 218, 1000, 563)),
            ((1080, 1920), (218, 0, 563, 1000)),
        ] {
            let view = DesktopViewport::fit((1000, 1000), desktop).unwrap();
            // The spare odd pixel stays at the right or bottom.
            assert_eq!((view.x, view.y, view.width, view.height), expected);
            assert!(view.position((0.0, 0.0), false).is_none());
            assert!(matches!(
                view.position((view.x.into(), view.y.into()), false),
                Some(InputEvent::MouseMove { x: 0, y: 0 })
            ));
            let end = (
                (view.x + view.width - 1).into(),
                (view.y + view.height - 1).into(),
            );
            assert!(matches!(
                view.position(end, false),
                Some(InputEvent::MouseMove { x: 65535, y: 65535 })
            ));
            assert!(matches!(
                view.position((-1.0, -1.0), true),
                Some(InputEvent::MouseMove { x: 0, y: 0 })
            ));
        }
        assert!(DesktopViewport::fit((0, 0), (1920, 1080)).is_none());
    }
}
