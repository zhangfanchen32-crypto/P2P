//! H.264 解码（MF 微软软件解码 MFT，同步路径）+ NV12 转换
//!
//! Phase 0 用软件解码验证管线与延迟；后续换 D3D11VA 硬解。

use anyhow::{anyhow, Context, Result};
use windows::core::Interface;
use windows::Win32::Media::MediaFoundation::{
    MFCreateMemoryBuffer, MFCreateMediaType, MFCreateSample, MFStartup, IMFActivate,
    IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MFTEnumEx, MFT_OUTPUT_DATA_BUFFER,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_LOW_LATENCY, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MFMediaType_Video, MFSTARTUP_NOSOCKET,
    MFVideoFormat_H264, MFVideoFormat_NV12, MF_VERSION, MFT_CATEGORY_VIDEO_DECODER,
    MFT_ENUM_FLAG, MFT_ENUM_FLAG_SYNCMFT, MFT_REGISTER_TYPE_INFO,
};

fn pack2(a: u32, b: u32) -> u64 {
    ((a as u64) << 32) | b as u64
}

/// 解码输出帧：NV12（Y 平面 + 交错 UV 平面）
pub struct Nv12Frame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    pub ts_100ns: u64,
}

pub struct MfDecoder {
    transform: IMFTransform,
    out_size: usize,
}

static MF_INIT: std::sync::OnceLock<()> = std::sync::OnceLock::new();

impl MfDecoder {
    /// width/height：流分辨率（协商类型需要 frame size）
    pub fn new(width: u32, height: u32) -> Result<Self> {
        MF_INIT.get_or_init(|| unsafe {
            let _ = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET);
        });
        unsafe {
            let in_type = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_H264,
            };
            let out_type = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_NV12,
            };
            let mut acts_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_DECODER,
                MFT_ENUM_FLAG(MFT_ENUM_FLAG_SYNCMFT.0),
                Some(&in_type),
                Some(&out_type),
                &mut acts_ptr,
                &mut count,
            )
            .context("MFTEnumEx 解码器失败")?;
            if count == 0 {
                anyhow::bail!("未找到软件 H.264 解码 MFT");
            }
            let acts = std::slice::from_raw_parts(acts_ptr, count as usize);
            let transform: IMFTransform = acts[0]
                .as_ref()
                .context("解码器激活列表为空")?
                .ActivateObject()?;
            windows::Win32::System::Com::CoTaskMemFree(Some(acts_ptr.cast()));

            // 低延迟模式：禁用解码器内部重排/缓冲（否则攒帧导致秒级延迟）
            transform
                .GetAttributes()?
                .SetUINT32(&MF_LOW_LATENCY, 1)?;

            let mt_in: IMFMediaType = MFCreateMediaType()?;
            mt_in.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            mt_in.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            mt_in.SetUINT64(&MF_MT_FRAME_SIZE, pack2(width, height))?;
            mt_in.SetUINT64(&MF_MT_FRAME_RATE, pack2(30, 1))?;
            transform
                .SetInputType(0, &mt_in, 0)
                .context("SetInputType(H264) 失败")?;

            let mt_out: IMFMediaType = MFCreateMediaType()?;
            mt_out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            mt_out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            mt_out.SetUINT64(&MF_MT_FRAME_SIZE, pack2(width, height))?;
            transform
                .SetOutputType(0, &mt_out, 0)
                .context("SetOutputType(NV12) 失败")?;

            let info = transform
                .GetOutputStreamInfo(0)
                .context("GetOutputStreamInfo 失败")?;
            Ok(Self {
                transform,
                out_size: info.cbSize.max(1) as usize,
            })
        }
    }

    /// 喂一段 H.264 码流（ts_100ns 原样带到输出），返回解码出的 NV12 帧
    pub fn decode(&mut self, packet: &[u8], ts_100ns: u64) -> Result<Vec<Nv12Frame>> {
        unsafe {
            if !packet.is_empty() {
                let buf: IMFMediaBuffer = MFCreateMemoryBuffer(packet.len() as u32)?;
                {
                    let mut ptr = std::ptr::null_mut::<u8>();
                    buf.Lock(&mut ptr, None, None)?;
                    std::ptr::copy_nonoverlapping(packet.as_ptr(), ptr, packet.len());
                    buf.Unlock()?;
                }
                buf.SetCurrentLength(packet.len() as u32)?;
                let sample = MFCreateSample()?;
                sample.AddBuffer(&buf)?;
                sample.SetSampleTime(ts_100ns as i64)?;
                self.transform.ProcessInput(0, &sample, 0)?;
            }
            self.drain()
        }
    }

    fn drain(&mut self) -> Result<Vec<Nv12Frame>> {
        unsafe {
            let mut frames = Vec::new();
            loop {
                let buf: IMFMediaBuffer = MFCreateMemoryBuffer(self.out_size as u32)?;
                let sample = MFCreateSample()?;
                sample.AddBuffer(&buf)?;
                let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(Some(sample)),
                    dwStatus: 0,
                    pEvents: std::mem::ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                match self.transform.ProcessOutput(0, &mut buffers, &mut status) {
                    Ok(()) => {
                        let out_sample = buffers[0].pSample.as_ref().context("输出样本为空")?;
                        let contiguous = out_sample.ConvertToContiguousBuffer()?;
                        let mut ptr = std::ptr::null_mut::<u8>();
                        let mut len = 0u32;
                        contiguous.Lock(&mut ptr, None, Some(&mut len))?;
                        let data = std::slice::from_raw_parts(ptr, len as usize).to_vec();
                        contiguous.Unlock()?;
                        let ts = out_sample.GetSampleTime().unwrap_or(0).max(0) as u64;
                        let (w, h) = self.current_size();
                        // ManuallyDrop 手动释放防 COM 泄漏（每帧一个 NV12 样本）
                        std::mem::ManuallyDrop::drop(&mut buffers[0].pSample);
                        std::mem::ManuallyDrop::drop(&mut buffers[0].pEvents);
                        frames.push(Nv12Frame {
                            width: w,
                            height: h,
                            data,
                            ts_100ns: ts,
                        });
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) => return Err(e.into()),
                }
            }
            Ok(frames)
        }
    }

    /// 从解码器当前输出类型取实际分辨率（首个 IDR 后才有效）
    fn current_size(&self) -> (u32, u32) {
        unsafe {
            let mt = match self.transform.GetOutputCurrentType(0) {
                Ok(mt) => mt,
                Err(_) => return (0, 0),
            };
            let packed = mt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            ((packed >> 32) as u32, packed as u32)
        }
    }
}

/// NV12 → BGRA（CPU，验证用；正式渲染走 shader 直接采样 NV12）
pub fn nv12_to_bgra(nv12: &[u8], width: u32, height: u32) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let y_plane = &nv12[..w * h];
    let uv_plane = &nv12[w * h..];
    let mut bgra = Vec::with_capacity(w * h * 4);
    for row in 0..h {
        let y_row = &y_plane[row * w..(row + 1) * w];
        let uv_row = &uv_plane[(row / 2) * w..(row / 2) * w + w];
        for col in 0..w {
            let y = (y_row[col] as f32 - 16.0) * 256.0;
            let u = (uv_row[col & !1] as f32 - 128.0) * 256.0;
            let v = (uv_row[col | 1] as f32 - 128.0) * 256.0;
            // 与 bgra_to_nv12 的现有系数配对，同时保留旧端的码流格式。
            let blue_delta = u / 44.0;
            let green_delta = (v + 85.0 * blue_delta) / 52.0;
            let red = (y - 157.0 * green_delta - 26.0 * blue_delta) / 230.0;
            let to_byte = |value: f32| value.clamp(0.0, 255.0).round() as u8;
            bgra.extend_from_slice(&[
                to_byte(red + blue_delta),
                to_byte(red + green_delta),
                to_byte(red),
                255,
            ]);
        }
    }
    bgra
}

/// BGRA → NV12（CPU 多核并行；正式路径后续换 GPU 视频处理器）
pub fn bgra_to_nv12(bgra: &[u8], width: u32, height: u32) -> Vec<u8> {
    use rayon::prelude::*;
    let (w, h) = (width as usize, height as usize);
    let mut nv12 = vec![0u8; w * h + w * h / 2];
    let (y, uv) = nv12.split_at_mut(w * h);

    // Y 平面：逐行并行
    y.par_chunks_exact_mut(w)
        .zip(bgra.par_chunks(w * 4))
        .for_each(|(dst, src)| {
            for col in 0..w {
                let b = src[col * 4] as u16;
                let g = src[col * 4 + 1] as u16;
                let r = src[col * 4 + 2] as u16;
                // 现有码流的亮度偏移和系数，逆变换见 nv12_to_bgra。
                dst[col] = ((16 * 256 + r * 47 + g * 157 + b * 26) >> 8).min(255) as u8;
            }
        });

    // UV 平面：隔行并行（2x2 下采样）
    uv.par_chunks_exact_mut(w)
        .enumerate()
        .for_each(|(row, dst)| {
            let src_row = row * 2;
            for col in 0..w / 2 {
                let mut b = 0u32;
                let mut g = 0u32;
                let mut r = 0u32;
                for dy in 0..2 {
                    let src = &bgra[((src_row + dy) * w + col * 2) * 4..];
                    for dx in 0..2 {
                        b += src[dx * 4] as u32;
                        g += src[dx * 4 + 1] as u32;
                        r += src[dx * 4 + 2] as u32;
                    }
                }
                let (b, g, r) = (b / 4, g / 4, r / 4);
                // 现有码流的色度系数，逆变换见 nv12_to_bgra。
                let u = 128i32 + (((b as i32 - r as i32) * 44) >> 8);
                let v =
                    128i32 + (((r as i32 - g as i32) * -52 + (r as i32 - b as i32) * 85) >> 8);
                dst[col * 2] = u.clamp(0, 255) as u8;
                dst[col * 2 + 1] = v.clamp(0, 255) as u8;
            }
        });
    nv12
}

#[cfg(test)]
mod tests {
    use super::{bgra_to_nv12, nv12_to_bgra};

    #[test]
    fn desktop_nv12_preserves_contrast_and_colors() {
        assert_eq!(nv12_to_bgra(&[16, 245, 16, 245, 128, 128], 2, 2), [
            0, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 255,
        ]);

        for color in [
            [128, 128, 128, 255],
            [0, 0, 255, 255],
            [0, 255, 0, 255],
            [255, 0, 0, 255],
            [127, 64, 0, 255],
        ] {
            let source = color.repeat(4);
            let nv12 = bgra_to_nv12(&source, 2, 2);
            let decoded = nv12_to_bgra(&nv12, 2, 2);
            for (actual, expected) in decoded.into_iter().zip(source) {
                assert!(actual.abs_diff(expected) <= 10, "color {color:?}: {actual} vs {expected}");
            }
        }
    }
}
