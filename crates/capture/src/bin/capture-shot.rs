//! 验证工具：抓一帧存成 PNG，确认采集管线可用
//! HDR 桌面前几帧常为黑帧，循环直到拿到有内容的帧

use anyhow::Result;
use capture::DesktopCapturer;

fn main() -> Result<()> {
    let mut cap = DesktopCapturer::new()?;
    let (w, h) = cap.size();
    println!("采集尺寸: {w}x{h}，格式码: {}", cap.format());
    let frame = loop {
        if let Some(f) = cap.grab()? {
            // 只统计 RGB（alpha 恒 255 会干扰判断）
            let rgb_sum: u32 = f.bgra.chunks_exact(4).map(|px| px[0] as u32 + px[1] as u32 + px[2] as u32).sum();
            let max = f
                .bgra
                .chunks_exact(4)
                .flat_map(|px| [px[0], px[1], px[2]])
                .max()
                .unwrap_or(0);
            println!("帧 rgb_sum={rgb_sum} rgb_max={max} 中心像素={:?}", {
                let i = (h as usize / 2 * w as usize + w as usize / 2) * 4;
                &f.bgra[i..i + 4]
            });
            if rgb_sum > 100_000 {
                break f;
            }
        }
    };
    println!(
        "抓到帧: {}x{} ({}字节) ts={}",
        frame.width, frame.height, frame.bgra.len(), frame.ts_us
    );
    // BGRA → RGBA 后存 PNG
    let mut rgba = frame.bgra.clone();
    for px in rgba.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    image::save_buffer(
        "capture-shot.png",
        &rgba,
        frame.width,
        frame.height,
        image::ColorType::Rgba8,
    )?;
    println!("已保存 capture-shot.png");
    Ok(())
}
