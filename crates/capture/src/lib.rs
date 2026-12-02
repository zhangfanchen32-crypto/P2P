//! DXGI Desktop Duplication 屏幕采集
//!
//! 用法：`DesktopCapturer::new()` 后循环调用 `grab()`。
//! 桌面无更新时返回 `None`；显示模式变化 / 锁屏导致 ACCESS_LOST 时自动重建。

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_FLAG, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIOutput, IDXGIOutput1, IDXGIOutputDuplication,
    IDXGIFactory1, IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_DESC, DXGI_OUTDUPL_FRAME_INFO,
};

pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// BGRA8 像素（紧凑排列，无行对齐）
    pub bgra: Vec<u8>,
    /// 采集时间戳（Unix 微秒）
    pub ts_us: u64,
}

pub struct DesktopCapturer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    output: IDXGIOutput,
    duplication: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    width: u32,
    height: u32,
    /// DXGI 格式码（87 = R16G16B16A16_FLOAT，HDR 桌面）
    format: i32,
    /// 当前 staging 纹理格式（与帧纹理格式惰性对齐）
    staging_format: i32,
}

/// FP16(scRGB linear) → 8bit sRGB 查表：HDR 桌面复制输出 FP16，SDR 内容亮度 ≤1.0
fn scrgb_lut() -> &'static [u8; 65536] {
    static LUT: std::sync::OnceLock<Box<[u8; 65536]>> = std::sync::OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = Box::new([0u8; 65536]);
        for (bits, out) in table.iter_mut().enumerate() {
            let h = bits as u16;
            let f = fp16_to_f32(h);
            // scRGB linear → sRGB gamma（近似 2.2），clamp SDR 范围
            let v = f.clamp(0.0, 1.0);
            let srgb = v.powf(1.0 / 2.2);
            *out = (srgb * 255.0 + 0.5) as u8;
        }
        table
    })
}

fn fp16_to_f32(h: u16) -> f32 {
    let sign = ((h >> 15) as u32) << 31;
    let exp = ((h >> 10) & 0x1f) as u32;
    let frac = (h & 0x03ff) as u32;
    if exp == 0 {
        // 次正规：值 = frac × 2^-24
        let v = (frac as f32) * 2f32.powi(-24);
        return if sign != 0 { -v } else { v };
    }
    if exp == 0x1f {
        // Inf/NaN：显示数据无意义，饱和处理（正 Inf → 远超白，clamp 后为白）
        return if sign != 0 { 0.0 } else { 1.0e9 };
    }
    let bits = sign | (((exp as i32 - 15 + 127) as u32) << 23) | (frac << 13);
    f32::from_bits(bits)
}

impl DesktopCapturer {
    /// 采集主显示器（枚举第一个有输出的适配器）
    pub fn new() -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let mut picked: Option<(IDXGIAdapter1, IDXGIOutput)> = None;
            for ai in 0..16u32 {
                let adapter: IDXGIAdapter1 = match factory.EnumAdapters1(ai) {
                    Ok(a) => a,
                    Err(_) => break,
                };
                for oi in 0..8u32 {
                    match adapter.EnumOutputs(oi) {
                        Ok(out) => {
                            picked = Some((adapter, out));
                            break;
                        }
                        Err(_) => break,
                    }
                }
                if picked.is_some() {
                    break;
                }
            }
            let (adapter, output) =
                picked.ok_or_else(|| anyhow!("未找到显示输出（无显示器？）"))?;

            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN, // 已指定 adapter，必须为 UNKNOWN
                HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("D3D11CreateDevice 失败")?;
            let device = device.context("device 为空")?;
            let context = context.context("context 为空")?;
            Self::duplicate(&device, &context, &output)
        }
    }

    fn duplicate(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        output: &IDXGIOutput,
    ) -> Result<Self> {
        unsafe {
            let output1: IDXGIOutput1 = output.cast().context("输出不支持 Duplication")?;
            let duplication = output1.DuplicateOutput(device).context("DuplicateOutput 失败")?;
            let desc: DXGI_OUTDUPL_DESC = duplication.GetDesc();
            let (width, height) = (desc.ModeDesc.Width, desc.ModeDesc.Height);
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: desc.ModeDesc.Format,
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging: Option<ID3D11Texture2D> = None;
            device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                .context("创建 staging 纹理失败")?;
            Ok(Self {
                device: device.clone(),
                context: context.clone(),
                output: output.clone(),
                duplication,
                staging: staging.context("staging 为空")?,
                width,
                height,
                format: desc.ModeDesc.Format.0,
                staging_format: desc.ModeDesc.Format.0,
            })
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// 桌面复制输出的像素格式（HDR 显示器为 R16G16B16A16_FLOAT）
    pub fn format(&self) -> i32 {
        unsafe { self.duplication.GetDesc().ModeDesc.Format.0 }
    }

    /// 抓取一帧（阻塞至多 timeout_ms 等待桌面更新）。无更新返回 Ok(None)。
    pub fn grab(&mut self) -> Result<Option<Frame>> {
        self.grab_inner(100)
    }

    /// 非等待版：立即返回当前状态
    pub fn grab_now(&mut self) -> Result<Option<Frame>> {
        self.grab_inner(0)
    }

    fn grab_inner(&mut self, timeout_ms: u32) -> Result<Option<Frame>> {
        let r = self.grab_once(timeout_ms);
        if r.is_err()
            && r.as_ref()
                .err()
                .unwrap()
                .chain()
                .any(|c| {
                    c.downcast_ref::<windows::core::Error>()
                        .is_some_and(|w| w.code() == DXGI_ERROR_ACCESS_LOST)
                })
        {
            // 全屏切换/锁屏/显示模式变化：重建 Duplication 后重试一次
            let rebuilt = Self::duplicate(&self.device, &self.context, &self.output)?;
            *self = rebuilt;
            return self.grab_once(timeout_ms);
        }
        r
    }

    fn grab_once(&mut self, timeout_ms: u32) -> Result<Option<Frame>> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            if let Err(e) = self.duplication.AcquireNextFrame(
                timeout_ms,
                &mut info,
                &mut resource,
            ) {
                if e.code() == DXGI_ERROR_WAIT_TIMEOUT {
                    return Ok(None);
                }
                return Err(e.into());
            }
            let result = (|| {
                let tex: ID3D11Texture2D = resource
                    .context("frame resource 为空")?
                    .cast()
                    .context("frame 不是纹理")?;

                // 帧纹理格式与 staging 不一致时（HDR/模式切换），按帧纹理重建 staging
                let mut tdesc = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut tdesc);
                #[cfg(feature = "debug-probe")]
                eprintln!(
                    "帧纹理格式={} 尺寸={}x{} RowPitch(上次map)未知 staging格式={}",
                    tdesc.Format.0, tdesc.Width, tdesc.Height, self.staging_format
                );
                if tdesc.Format.0 != self.staging_format
                    || (tdesc.Width, tdesc.Height) != (self.width, self.height)
                {
                    let mut new_staging: Option<ID3D11Texture2D> = None;
                    let sdesc = D3D11_TEXTURE2D_DESC {
                        Width: tdesc.Width,
                        Height: tdesc.Height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: tdesc.Format,
                        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_STAGING,
                        BindFlags: 0,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        MiscFlags: 0,
                    };
                    self.device
                        .CreateTexture2D(&sdesc, None, Some(&mut new_staging))
                        .context("重建 staging 失败")?;
                    self.staging = new_staging.context("staging 为空")?;
                    self.staging_format = tdesc.Format.0;
                    self.width = tdesc.Width;
                    self.height = tdesc.Height;
                    self.format = tdesc.Format.0;
                }

                // D3D11 的 CopyResource 对格式不匹配是静默忽略（无返回值），所以上面必须先对齐格式
                self.context.CopyResource(&self.staging, &tex);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context.Map(
                    &self.staging,
                    0,
                    D3D11_MAP_READ,
                    0,
                    Some(&mut mapped),
                )?;
                let (w, h) = (self.width as usize, self.height as usize);
                let stride = mapped.RowPitch as usize;
                let mut bgra = Vec::with_capacity(w * h * 4);
                let src = mapped.pData as *const u8;
                // 以 RowPitch 反推每像素字节数：4=BGRA8，8=FP16（HDR）
                // 部分驱动在 HDR 下 desc 报 FP16 但行距仍为 4 字节/像素——相信 RowPitch
                let bytes_per_px = stride / w.max(1);
                match bytes_per_px {
                    8 => {
                        // R16G16B16A16_FLOAT：scRGB FP16 → sRGB BGRA8，查表转换
                        let lut = scrgb_lut();
                        let src16 = src as *const u16;
                        let px_per_row = stride / 8;
                        for row in 0..h {
                            let line =
                                std::slice::from_raw_parts(src16.add(row * px_per_row), w * 4);
                            for px in line.chunks_exact(4) {
                                // 内存顺序 R,G,B,A（FP16）
                                bgra.push(lut[px[2] as usize]); // B
                                bgra.push(lut[px[1] as usize]); // G
                                bgra.push(lut[px[0] as usize]); // R
                                bgra.push(255);
                            }
                        }
                    }
                    _ => {
                        for row in 0..h {
                            let line =
                                std::slice::from_raw_parts(src.add(row * stride), w * 4);
                            bgra.extend_from_slice(line);
                        }
                    }
                }
                self.context.Unmap(&self.staging, 0);
                Ok::<_, anyhow::Error>(Some(Frame {
                    width: self.width,
                    height: self.height,
                    bgra,
                    ts_us: now_us(),
                }))
            })();
            let released = self.duplication.ReleaseFrame();
            result.and_then(|frame| { released?; Ok(frame) })
        }
    }
}

pub fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}
