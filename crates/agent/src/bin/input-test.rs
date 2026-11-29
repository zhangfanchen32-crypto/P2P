//! 验证工具：注入一次鼠标画圈动作，肉眼确认注入链路可用

use anyhow::Result;
use proto::InputEvent;

fn main() -> Result<()> {
    println!("3 秒后开始画圈（请把鼠标放到圆心）...");
    std::thread::sleep(std::time::Duration::from_secs(3));
    let cx = 32768i32;
    let cy = 32768i32;
    let r = 8000;
    for i in 0..120 {
        let a = i as f64 / 120.0 * std::f64::consts::TAU;
        let x = (cx as f64 + r as f64 * a.cos()) as u16;
        let y = (cy as f64 + r as f64 * a.sin()) as u16;
        agent::input::inject(&InputEvent::MouseMove { x, y })?;
        std::thread::sleep(std::time::Duration::from_millis(16));
    }
    println!("完成");
    Ok(())
}
