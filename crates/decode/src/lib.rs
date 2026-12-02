//! H.264 解码（MF 微软软件解码 MFT，同步路径）+ NV12 转换
//!
//! Phase 0 用软件解码验证管线与延迟；后续换 D3D11VA 硬解。

use anyhow::{ensure, Context, Result};
use windows::Win32::Media::MediaFoundation::{
    MFCreateMemoryBuffer, MFCreateMediaType, MFCreateSample, MFStartup, IMFActivate,
    IMFMediaBuffer, IMFMediaType, IMFTransform, MFTEnumEx, MFT_OUTPUT_DATA_BUFFER,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_DEFAULT_STRIDE,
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
    pub matrix: ColorMatrix,
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    pub ts_100ns: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ColorMatrix {
    Legacy,
    Bt709,
}

pub struct MfDecoder {
    transform: IMFTransform,
    out_size: usize,
    width: u32,
    height: u32,
    stride: usize,
    coded_height: usize,
}

static MF_INIT: std::sync::OnceLock<()> = std::sync::OnceLock::new();

impl MfDecoder {
    /// width/height：流分辨率（协商类型需要 frame size）
    pub fn new(width: u32, height: u32) -> Result<Self> {
        Self::with_fps(width, height, 30)
    }

    pub fn with_fps(width: u32, height: u32, fps: u32) -> Result<Self> {
        ensure!(fps > 0, "无效的视频帧率");
        ensure!(width > 0 && height > 0 && width % 2 == 0 && height % 2 == 0, "NV12 需要正偶数宽高");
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
            mt_in.SetUINT64(&MF_MT_FRAME_RATE, pack2(fps, 1))?;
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
                width,
                height,
                stride: transform.GetOutputCurrentType(0)?.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(width) as usize,
                coded_height: height as usize,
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
                let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
                let sample = std::mem::ManuallyDrop::take(&mut buffers[0].pSample);
                std::mem::ManuallyDrop::drop(&mut buffers[0].pEvents);
                match result {
                    Ok(()) => {
                        let out_sample = sample.context("输出样本为空")?;
                        let contiguous = out_sample.ConvertToContiguousBuffer()?;
                        let mut ptr = std::ptr::null_mut::<u8>();
                        let mut len = 0u32;
                        contiguous.Lock(&mut ptr, None, Some(&mut len))?;
                        let data = self.visible_nv12(std::slice::from_raw_parts(ptr, len as usize));
                        contiguous.Unlock()?;
                        let ts = out_sample.GetSampleTime().unwrap_or(0).max(0) as u64;
                        frames.push(Nv12Frame {
                            matrix: ColorMatrix::Legacy,
                            width: self.width,
                            height: self.height,
                            data: data?,
                            ts_100ns: ts,
                        });
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.renegotiate_nv12()?,
                    Err(e) => return Err(e.into()),
                }
            }
            Ok(frames)
        }
    }

    fn renegotiate_nv12(&mut self) -> Result<()> {
        unsafe {
            let mut index = 0;
            loop {
                let mt = self.transform.GetOutputAvailableType(0, index).context("找不到 NV12 解码输出")?;
                if mt.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12 {
                    index += 1;
                    continue;
                }
                let size = mt.GetUINT64(&MF_MT_FRAME_SIZE)?;
                let (width, height) = ((size >> 32) as u32, size as u32);
                ensure!(width >= self.width && height >= self.height, "解码输出小于协商的桌面尺寸");
                self.transform.SetOutputType(0, &mt, 0)?;
                self.stride = mt.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(width) as usize;
                self.coded_height = height as usize;
                self.out_size = self.transform.GetOutputStreamInfo(0)?.cbSize as usize;
                return Ok(());
            }
        }
    }

    fn visible_nv12(&self, raw: &[u8]) -> Result<Vec<u8>> {
        let (w,h) = (self.width as usize, self.height as usize);
        let y_bytes = self.stride.checked_mul(self.coded_height).context("解码尺寸溢出")?;
        ensure!(w <= self.stride && h <= self.coded_height && y_bytes <= raw.len()
            && self.stride.checked_mul(h / 2).is_some_and(|size| size <= raw.len() - y_bytes),
            "NV12 解码缓冲区与协商的布局不符");
        if self.stride == w && self.coded_height == h {
            return Ok(raw[..y_bytes + w*(h/2)].to_vec());
        }
        let mut visible = Vec::with_capacity(w*h + w*(h/2));
        for (plane, rows) in [(&raw[..y_bytes],h), (&raw[y_bytes..],h/2)] {
            for row in plane.chunks_exact(self.stride).take(rows) {
                visible.extend_from_slice(&row[..w]);
            }
        }
        Ok(visible)
    }
}

/// NV12 → BGRA（CPU，验证用；正式渲染走 shader 直接采样 NV12）
pub fn nv12_to_bgra(nv12: &[u8], width: u32, height: u32) -> Vec<u8> {
    unpack_nv12(nv12, width, height, ColorMatrix::Legacy)
}

pub fn unpack_nv12(nv12: &[u8], width: u32, height: u32, matrix: ColorMatrix) -> Vec<u8> {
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
            if matrix == ColorMatrix::Bt709 {
                let luma = y * (255.0 / (256.0 * 219.0));
                let cb = u * (255.0 / (256.0 * 224.0));
                let cr = v * (255.0 / (256.0 * 224.0));
                let b = luma + 1.8556 * cb;
                let r = luma + 1.5748 * cr;
                let g = luma - 0.187324 * cb - 0.468124 * cr;
                bgra.extend_from_slice(&[b.round() as u8, g.round() as u8, r.round() as u8, 255]);
                continue;
            }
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
    pack_nv12(bgra, width, height, ColorMatrix::Legacy)
}

pub fn pack_nv12(bgra: &[u8], width: u32, height: u32, matrix: ColorMatrix) -> Vec<u8> {
    use rayon::prelude::*;
    let (w, h) = (width as usize, height as usize);
    let mut nv12 = vec![0u8; w * h + w * h / 2];
    let (y, uv) = nv12.split_at_mut(w * h);

    // Y 平面：逐行并行
    y.par_chunks_exact_mut(w)
        .zip(bgra.par_chunks(w * 4))
        .for_each(|(dst, src)| {
            for col in 0..w {
                let b = i32::from(src[col * 4]);
                let g = i32::from(src[col * 4 + 1]);
                let r = i32::from(src[col * 4 + 2]);
                let luma = match matrix {
                    ColorMatrix::Bt709 => (11966 * r + 40254 * g + 4064 * b + 32768) >> 16,
                    ColorMatrix::Legacy => (47 * r + 157 * g + 26 * b + 128) >> 8,
                };
                dst[col] = (16 + luma) as u8;
            }
        });

    // UV 平面：隔行并行（2x2 下采样）
    uv.par_chunks_exact_mut(w)
        .enumerate()
        .for_each(|(row, dst)| {
            let src_row = row * 2;
            for col in 0..w / 2 {
                let mut b = 0i32;
                let mut g = 0i32;
                let mut r = 0i32;
                for dy in 0..2 {
                    let src = &bgra[((src_row + dy) * w + col * 2) * 4..];
                    for dx in 0..2 {
                        b += i32::from(src[dx * 4]);
                        g += i32::from(src[dx * 4 + 1]);
                        r += i32::from(src[dx * 4 + 2]);
                    }
                }
                if matrix == ColorMatrix::Bt709 {
                    // 16-bit fixed point, limited range. Sums cover four source pixels.
                    let cb = (28784*(b-g) - 6596*(r-g) + 131072) >> 18;
                    let cr = (28784*(r-g) - 2639*(b-g) + 131072) >> 18;
                    dst[col * 2] = (128 + cb) as u8;
                    dst[col * 2 + 1] = (128 + cr) as u8;
                    continue;
                }
                // 对整个 2x2 块只舍入一次。解码端从 U 还原 B-R，再用它和 V 还原 G-R。
                // 用实际发出的整数 U 求 V，避免 U 的量化误差再次计入 G-R。
                const SCALE: i32 = 4 * 256;
                let u = (44 * (b - r) + SCALE / 2).div_euclid(SCALE);
                let v_scale = 44 * SCALE;
                let v = (52 * 44 * (g - r) - 85 * SCALE * u + v_scale / 2).div_euclid(v_scale);
                dst[col * 2] = (128 + u) as u8;
                dst[col * 2 + 1] = (128 + v) as u8;
            }
        });
    nv12
}

#[cfg(test)]
mod tests {
    use super::{bgra_to_nv12, nv12_to_bgra};

    #[test]
    fn bt709_limited_color_bars() {
        use super::{pack_nv12, unpack_nv12, ColorMatrix::Bt709};
        for (rgb, yuv) in [
            ([0, 0, 0], [16, 128, 128]), ([255, 255, 255], [235, 128, 128]),
            ([255, 0, 0], [63, 102, 240]), ([0, 255, 0], [173, 42, 26]),
            ([0, 0, 255], [32, 240, 118]),
        ] {
            let [r, g, b] = rgb;
            let source = [b, g, r, 255].repeat(4);
            let raw = pack_nv12(&source, 2, 2, Bt709);
            assert_eq!([raw[0], raw[4], raw[5]], yuv);
            let decoded = unpack_nv12(&raw, 2, 2, Bt709);
            assert!(source.iter().zip(decoded).all(|(a, b)| a.abs_diff(b) <= 2));
        }
    }

    #[test]
    fn near_gray_desktop_patches_stay_neutral() {
        for gray in 2u8..=253 {
            for tint in [[1, 0, 0], [0, 1, 0], [0, 0, 1], [1, 1, 0], [1, 0, 1], [0, 1, 1]] {
                let color = [gray + tint[0], gray + tint[1], gray + tint[2], 255];
                let source = color.repeat(4);
                let raw = bgra_to_nv12(&source, 2, 2);
                let decoded = nv12_to_bgra(&raw, 2, 2);
                assert!(decoded.iter().zip(&source).all(|(a, b)| a.abs_diff(*b) <= 2),
                    "BGRA {color:?} became {:?}", &decoded[..4]);
            }
        }
    }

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
