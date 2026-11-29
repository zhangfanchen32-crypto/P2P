//! Media Foundation 硬件 H.264 编码器（异步 MFT）
//!
//! 枚举系统硬件编码 MFT（本机 RTX 4060 → NVIDIA H.264 Encoder MFT）。
//! 低延迟配置：AVLowLatencyMode + CBR。输入 NV12，输出 H.264 Annex-B 码流。
//!
//! TODO: 枚举不到硬件 MFT 时回退软件编码 MFT（同步路径）。

use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use windows::core::Interface;
use windows::Win32::Media::MediaFoundation::{
    ICodecAPI, IMFAsyncCallback, IMFAsyncResult, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncCommonRealTime,
    CODECAPI_AVLowLatencyMode, CODECAPI_AVEncVideoForceKeyFrame, MFCreateAttributes,
    MFCreateMemoryBuffer, MFCreateMediaType, MFCreateSample, MFCreateSinkWriterFromURL,
    MFStartup, IMFActivate, IMFAttributes, IMFMediaBuffer, IMFMediaEvent,
    IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFSinkWriter, IMFTransform, MFTEnumEx,
    MF_EVENT_FLAG_NO_WAIT, MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SUBTYPE, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MFMediaType_Video,
    MFSTARTUP_NOSOCKET, MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    MF_VERSION, METransformHaveOutput, METransformNeedInput, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_FLAG, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_REGISTER_TYPE_INFO, MF_TRANSFORM_ASYNC_UNLOCK,
};

/// 编码输出：一段 H.264 码流（通常是一个 access unit）
#[derive(Debug, Clone)]
pub struct EncodedPacket {
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub ts_100ns: u64,
}

/// CodecAPI 设置值
enum CodecVal {
    Bool(bool),
    U32(u32),
}

pub struct MfEncoder {
    transform: IMFTransform,
    event_gen: IMFMediaEventGenerator,
    codec_api: ICodecAPI,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    /// 事件计数（Invoke 回调线程更新，encode 消费）
    events: std::sync::Arc<std::sync::Mutex<EventCounts>>,
    /// 回调对象（保活）
    _cb: IMFAsyncCallback,
    /// 编码器内部的待取编码包
    pending: Vec<EncodedPacket>,
    /// MFT 内部相对时间（从 0 递增）
    next_ts_100ns: u64,
    frame_dur_100ns: u64,
    /// 已提交帧的采集时间戳队列（FIFO 映射输出帧 → 采集 ts）
    submitted_ts: std::collections::VecDeque<u64>,
}

/// 异步 MFT 事件计数
#[derive(Default)]
struct EventCounts {
    need_input: u32,
    have_output: u32,
}

/// BeginGetEvent 回调：每次被调时把事件队列清空并累计到计数器。
/// re-arm 由 encode()（agent 线程）完成——避免回调内自引用的复杂性。
#[windows::core::implement(IMFAsyncCallback)]
struct EventCallback {
    counts: std::sync::Arc<std::sync::Mutex<EventCounts>>,
}

impl windows::Win32::Media::MediaFoundation::IMFAsyncCallback_Impl for EventCallback_Impl {
    fn GetParameters(&self, pdwflags: *mut u32, pdwqueue: *mut u32) -> windows_core::Result<()> {
        unsafe {
            *pdwflags = 0;
            *pdwqueue = 0; // 同步执行
        }
        Ok(())
    }

    fn Invoke(&self, pasyncresult: Option<&IMFAsyncResult>) -> windows_core::Result<()> {
        unsafe {
            let Some(result) = pasyncresult else {
                return Ok(());
            };
            let state = result.GetState()?;
            let gen: IMFMediaEventGenerator = state.cast()?;
            // 清空事件队列，累计计数
            loop {
                let ev: IMFMediaEvent = match gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Ok(e) => e,
                    Err(_) => break, // 无事件
                };
                let ty = ev.GetType()?;
                let mut counts = self.counts.lock().unwrap();
                if ty == METransformNeedInput.0 as u32 {
                    counts.need_input += 1;
                } else if ty == METransformHaveOutput.0 as u32 {
                    counts.have_output += 1;
                }
            }
        }
        Ok(())
    }
}

static MF_INIT: std::sync::OnceLock<()> = std::sync::OnceLock::new();

fn mf_init() {
    MF_INIT.get_or_init(|| unsafe {
        // 失败吞掉：多半是已初始化
        let _ = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET);
    });
}

impl MfEncoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_kbps: u32) -> Result<Self> {
        mf_init();
        unsafe {
            let in_type = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_NV12,
            };
            let out_type = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_H264,
            };
            let mut acts_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0),
                Some(&in_type),
                Some(&out_type),
                &mut acts_ptr,
                &mut count,
            )
            .context("MFTEnumEx 失败")?;
            if count == 0 {
                bail!("未枚举到硬件 H.264 编码 MFT");
            }
            let acts = std::slice::from_raw_parts(acts_ptr, count as usize);
            let transform: IMFTransform = acts[0]
                .as_ref()
                .context("激活列表为空")?
                .ActivateObject()
                .context("激活编码 MFT 失败")?;
            windows::Win32::System::Com::CoTaskMemFree(Some(acts_ptr.cast()));
            tracing::info!(count, "枚举到硬件编码 MFT");

            // 解锁异步模式
            transform
                .GetAttributes()
                .context("GetAttributes 失败")?
                .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                .context("解锁异步 MFT 失败")?;
            let event_gen = transform.cast::<IMFMediaEventGenerator>()?;
            let codec_api = transform.cast::<ICodecAPI>()?;

            // 事件计数 + BeginGetEvent 回调对象
            let events = std::sync::Arc::new(std::sync::Mutex::new(EventCounts::default()));
            let cb: IMFAsyncCallback = EventCallback { counts: events.clone() }.into();

            let mut enc = Self {
                transform: transform.clone(),
                event_gen: event_gen.clone(),
                codec_api,
                width,
                height,
                fps,
                bitrate_kbps,
                events: events.clone(),
                _cb: cb.clone(),
                pending: Vec::new(),
                next_ts_100ns: 0,
                frame_dur_100ns: 10_000_000 / fps.max(1) as u64,
                submitted_ts: std::collections::VecDeque::new(),
            };

            // 低延迟 + CBR 码控：可选能力，逐项尽力而为（厂商 MFT 支持度不一）
            for (guid, set, name) in [
                (
                    &CODECAPI_AVLowLatencyMode,
                    CodecVal::Bool(true),
                    "AVLowLatencyMode",
                ),
                (
                    &CODECAPI_AVEncCommonRealTime,
                    CodecVal::Bool(true),
                    "AVEncCommonRealTime",
                ),
                (
                    &CODECAPI_AVEncCommonRateControlMode,
                    CodecVal::U32(1),
                    "RateControlMode=CBR",
                ),
                (
                    &CODECAPI_AVEncCommonMeanBitRate,
                    CodecVal::U32(bitrate_kbps * 1000),
                    "MeanBitRate",
                ),
            ] {
                let r = match set {
                    CodecVal::Bool(b) => enc.set_codec_bool(guid, b),
                    CodecVal::U32(v) => enc.set_codec_u32(guid, v),
                };
                if let Err(e) = r {
                    tracing::warn!("CodecAPI {name} 不支持，跳过: {e}");
                }
            }

            enc.set_types()?;
            let _ = enc.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = enc.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);

            // 启动事件回调（BeginGetEvent 一次只投递一次 Invoke；
            // 之后 encode() 每次消费事件后 re-arm）
            let gen_unk: windows::core::IUnknown = event_gen.cast()?;
            event_gen.BeginGetEvent(&cb, Some(&gen_unk))?;

            // 预热：等第一个 NeedInput 事件（Invoke 会清空队列更新计数）
            let deadline = Instant::now() + Duration::from_millis(500);
            loop {
                if enc.events.lock().unwrap().need_input > 0 {
                    break;
                }
                if Instant::now() > deadline {
                    bail!("编码器未进入流状态（500ms 内无 NeedInput 事件）");
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(enc)
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// 强制下一帧为关键帧（控制端请求画面刷新用）
    pub fn force_keyframe(&mut self) -> Result<()> {
        self.set_codec_u32(&CODECAPI_AVEncVideoForceKeyFrame, 1)
    }

    /// 喂一帧 NV12（ts_us 为采集时间戳），消费事件计数产出编码包。
    /// 驱动模型：Invoke 回调清空事件队列累计计数 → encode() 消费计数（喂帧/取输出）→ re-arm。
    /// MFT 内部时间用从 0 递增的相对时间；输出包 FIFO 映射回采集时间。
    pub fn encode(&mut self, nv12: &[u8], ts_us: u64) -> Result<Vec<EncodedPacket>> {
        unsafe {
            // 1. 读事件计数快照并归零（Invoke 并发追加，逐项扣减）
            let (mut need, mut have) = {
                let mut c = self.events.lock().unwrap();
                let r = (c.need_input, c.have_output);
                c.need_input = 0;
                c.have_output = 0;
                r
            };

            // 2. 消费 NeedInput：喂当前帧
            if need > 0 {
                let sample = self.make_input_sample(nv12, self.next_ts_100ns)?;
                self.transform
                    .ProcessInput(0, &sample, 0)
                    .context("ProcessInput 失败")?;
                self.next_ts_100ns += self.frame_dur_100ns;
                self.submitted_ts.push_back(ts_us);
                need -= 1;
                self.events.lock().unwrap().need_input = need; // 余量写回
            }

            // 3. 消费 HaveOutput：逐个单次 ProcessOutput（每次事件仅一次调用）
            while have > 0 {
                have -= 1;
                match self.drain_output() {
                    Ok(pkts) => self.pending.extend(pkts),
                    Err(e)
                        if e.downcast_ref::<windows::core::Error>().is_some_and(|w| {
                            w.code()
                                == windows::Win32::Media::MediaFoundation::MF_E_TRANSFORM_NEED_MORE_INPUT
                        }) =>
                    {
                        break; // 计数虚高/解码器尚无数据
                    }
                    Err(e) => return Err(e),
                }
            }
            self.events.lock().unwrap().have_output = have; // 余量写回

            // 4. re-arm：重新挂回调（每次 BeginGetEvent 对应一次 Invoke）
            let gen_unk: windows::core::IUnknown = self.event_gen.cast()?;
            self.event_gen.BeginGetEvent(&self._cb, Some(&gen_unk))?;
        }
        Ok(std::mem::take(&mut self.pending))
    }

    fn make_input_sample(&self, nv12: &[u8], ts_100ns: u64) -> Result<IMFSample> {
        unsafe {
            let buf: IMFMediaBuffer = MFCreateMemoryBuffer(nv12.len() as u32)?;
            {
                let mut ptr = std::ptr::null_mut::<u8>();
                buf.Lock(&mut ptr, None, None)?;
                std::ptr::copy_nonoverlapping(nv12.as_ptr(), ptr, nv12.len());
                buf.Unlock()?;
            }
            buf.SetCurrentLength(nv12.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime(ts_100ns as i64)?;
            sample.SetSampleDuration(self.frame_dur_100ns as i64)?;
            Ok(sample)
        }
    }

    /// 非阻塞泵事件；HaveOutput → 立即取输出存入 pending
    fn pump(&mut self) -> Result<()> {
        // 已由 Invoke 回调 + encode() 消费计数取代（保留空实现仅为编译过渡，调用处已移除）
        Ok(())
    }

    fn drain_output(&mut self) -> Result<Vec<EncodedPacket>> {
        unsafe {
            // 异步 MFT 铁律：每次 METransformHaveOutput 事件只调一次 ProcessOutput。
            // 没有事件时的投机调用返回 E_UNEXPECTED（而非 NEED_MORE_INPUT）——
            // 之前所有组合失败都是这个循环造成的（首次成功后循环把它炸掉并丢数据）。
            // dwFlags 含 PROVIDES_SAMPLES(0x1) → pSample 传 None 由 MFT 自供；
            // pEvents 必须是 MFCreateCollection 创建的集合。
            let events = windows::Win32::Media::MediaFoundation::MFCreateCollection()?;
            let mut buffers = [windows::Win32::Media::MediaFoundation::MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(Some(events)),
            }];
            let mut out_status = 0u32;
            self.transform
                .ProcessOutput(0, &mut buffers, &mut out_status)
                .map_err(|e| anyhow::Error::new(e).context("ProcessOutput 失败"))?;
            let out_sample = buffers[0]
                .pSample
                .as_ref()
                .context("输出样本为空（PROVIDES_SAMPLES 未回填？）")?;
            let contiguous = out_sample.ConvertToContiguousBuffer()?;
            let mut ptr = std::ptr::null_mut::<u8>();
            let mut len = 0u32;
            contiguous.Lock(&mut ptr, None, Some(&mut len))?;
            let data = std::slice::from_raw_parts(ptr, len as usize).to_vec();
            contiguous.Unlock()?;
            // ManuallyDrop 不随数组释放：手动释放 MFT 回填的样本/事件集合防 COM 泄漏
            std::mem::ManuallyDrop::drop(&mut buffers[0].pSample);
            std::mem::ManuallyDrop::drop(&mut buffers[0].pEvents);
            // FIFO 映射：输出帧对应最早提交且未输出的输入帧
            let cap_ts = self.submitted_ts.pop_front().unwrap_or(0);
            Ok(vec![EncodedPacket {
                keyframe: is_idr(&data),
                data,
                ts_100ns: cap_ts.saturating_mul(10),
            }])
        }
    }

    fn set_types(&self) -> Result<()> {
        unsafe {
            // 输出类型 H264
            let mt_out: IMFMediaType = MFCreateMediaType()?;
            mt_out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            mt_out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            mt_out.SetUINT64(&MF_MT_FRAME_SIZE, pack2(self.width, self.height))?;
            mt_out.SetUINT64(&MF_MT_FRAME_RATE, pack2(self.fps, 1))?;
            mt_out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack2(1, 1))?;
            mt_out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            mt_out.SetUINT32(&MF_MT_AVG_BITRATE, self.bitrate_kbps * 1000)?;
            self.transform
                .SetOutputType(0, &mt_out, 0)
                .context("SetOutputType(H264) 失败")?;

            // 输入类型 NV12
            let mt_in: IMFMediaType = MFCreateMediaType()?;
            mt_in.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            mt_in.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            mt_in.SetUINT64(&MF_MT_FRAME_SIZE, pack2(self.width, self.height))?;
            mt_in.SetUINT64(&MF_MT_FRAME_RATE, pack2(self.fps, 1))?;
            mt_in.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            self.transform
                .SetInputType(0, &mt_in, 0)
                .context("SetInputType(NV12) 失败")?;
        }
        Ok(())
    }

    fn set_codec_bool(&self, guid: &windows::core::GUID, val: bool) -> Result<()> {
        unsafe {
            let v = windows::core::VARIANT::from(val);
            self.codec_api.SetValue(guid, &v)?;
        }
        Ok(())
    }

    fn set_codec_u32(&self, guid: &windows::core::GUID, val: u32) -> Result<()> {
        unsafe {
            let v = windows::core::VARIANT::from(val);
            self.codec_api.SetValue(guid, &v)?;
        }
        Ok(())
    }
}

impl Drop for MfEncoder {
    fn drop(&mut self) {
        unsafe {
            self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }
}

/// 同步软件 H.264 编码 MFT（Microsoft H264 Encoder MFT）——管线兜底路径。
/// 硬件异步 MFT 事件协议的坑修完前，先用它打通全链路测延迟（编码延迟略高）。
pub struct SyncMfEncoder {
    transform: IMFTransform,
    frame_dur_100ns: u64,
    next_ts_100ns: u64,
    out_size: usize,
}

impl SyncMfEncoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_kbps: u32) -> Result<Self> {
        mf_init();
        unsafe {
            let in_type = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_NV12,
            };
            let out_type = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_H264,
            };
            let mut acts_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG(MFT_ENUM_FLAG_SYNCMFT.0),
                Some(&in_type),
                Some(&out_type),
                &mut acts_ptr,
                &mut count,
            )
            .context("MFTEnumEx 软件编码器失败")?;
            if count == 0 {
                bail!("未找到软件 H.264 编码 MFT");
            }
            let acts = std::slice::from_raw_parts(acts_ptr, count as usize);
            let transform: IMFTransform = acts[0]
                .as_ref()
                .context("编码器列表为空")?
                .ActivateObject()
                .context("激活软件编码 MFT 失败")?;
            windows::Win32::System::Com::CoTaskMemFree(Some(acts_ptr.cast()));
            eprintln!("[encode] 使用软件 H.264 编码 MFT（兜底路径）");

            // CBR 码控尽力而为
            let codec_api = transform.cast::<ICodecAPI>();
            if let Ok(codec_api) = codec_api {
                let _ = set_bool(&codec_api, &CODECAPI_AVLowLatencyMode, true);
                let _ = set_u32(&codec_api, &CODECAPI_AVEncCommonRateControlMode, 1);
                let _ = set_u32(&codec_api, &CODECAPI_AVEncCommonMeanBitRate, bitrate_kbps * 1000);
            }

            let mt_out: IMFMediaType = MFCreateMediaType()?;
            mt_out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            mt_out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            mt_out.SetUINT64(&MF_MT_FRAME_SIZE, pack2(width, height))?;
            mt_out.SetUINT64(&MF_MT_FRAME_RATE, pack2(fps, 1))?;
            mt_out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            mt_out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_kbps * 1000)?;
            transform.SetOutputType(0, &mt_out, 0).context("SetOutputType 失败")?;

            let mt_in: IMFMediaType = MFCreateMediaType()?;
            mt_in.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            mt_in.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            mt_in.SetUINT64(&MF_MT_FRAME_SIZE, pack2(width, height))?;
            mt_in.SetUINT64(&MF_MT_FRAME_RATE, pack2(fps, 1))?;
            mt_in.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            transform.SetInputType(0, &mt_in, 0).context("SetInputType 失败")?;

            let info = transform.GetOutputStreamInfo(0)?;
            Ok(Self {
                transform,
                frame_dur_100ns: 10_000_000 / fps.max(1) as u64,
                next_ts_100ns: 0,
                out_size: info.cbSize.max(256 * 1024) as usize,
            })
        }
    }

    /// 喂一帧 NV12，泵出编码包（ts_100ns 携带采集时间）
    pub fn encode(&mut self, nv12: &[u8], ts_us: u64) -> Result<Vec<EncodedPacket>> {
        unsafe {
            let buf: IMFMediaBuffer = MFCreateMemoryBuffer(nv12.len() as u32)?;
            {
                let mut ptr = std::ptr::null_mut::<u8>();
                buf.Lock(&mut ptr, None, None)?;
                std::ptr::copy_nonoverlapping(nv12.as_ptr(), ptr, nv12.len());
                buf.Unlock()?;
            }
            buf.SetCurrentLength(nv12.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime(self.next_ts_100ns as i64)?;
            sample.SetSampleDuration(self.frame_dur_100ns as i64)?;
            self.next_ts_100ns += self.frame_dur_100ns;
            self.transform
                .ProcessInput(0, &sample, 0)
                .context("ProcessInput 失败")?;

            let mut packets = Vec::new();
            loop {
                let out_buf: IMFMediaBuffer = MFCreateMemoryBuffer(self.out_size as u32)?;
                let out_sample = MFCreateSample()?;
                out_sample.AddBuffer(&out_buf)?;
                let mut buffers = [windows::Win32::Media::MediaFoundation::MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(Some(out_sample)),
                    dwStatus: 0,
                    pEvents: std::mem::ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                match self.transform.ProcessOutput(0, &mut buffers, &mut status) {
                    Ok(()) => {
                        let out = buffers[0].pSample.as_ref().context("输出样本为空")?;
                        let contiguous = out.ConvertToContiguousBuffer()?;
                        let mut ptr = std::ptr::null_mut::<u8>();
                        let mut len = 0u32;
                        contiguous.Lock(&mut ptr, None, Some(&mut len))?;
                        let data = std::slice::from_raw_parts(ptr, len as usize).to_vec();
                        contiguous.Unlock()?;
                        // ManuallyDrop 手动释放防 COM 泄漏（每帧一个 NV12 输出样本）
                        std::mem::ManuallyDrop::drop(&mut buffers[0].pSample);
                        std::mem::ManuallyDrop::drop(&mut buffers[0].pEvents);
                        if !data.is_empty() {
                            packets.push(EncodedPacket {
                                keyframe: is_idr(&data),
                                data,
                                ts_100ns: ts_us.saturating_mul(10),
                            });
                        }
                    }
                    Err(e)
                        if e.code()
                            == windows::Win32::Media::MediaFoundation::MF_E_TRANSFORM_NEED_MORE_INPUT =>
                    {
                        break;
                    }
                    Err(e) => return Err(anyhow::Error::new(e).context("ProcessOutput 失败")),
                }
            }
            Ok(packets)
        }
    }
}

fn set_bool(api: &ICodecAPI, guid: &windows::core::GUID, val: bool) -> Result<()> {
    unsafe { api.SetValue(guid, &windows::core::VARIANT::from(val))? }
    Ok(())
}

fn set_u32(api: &ICodecAPI, guid: &windows::core::GUID, val: u32) -> Result<()> {
    unsafe { api.SetValue(guid, &windows::core::VARIANT::from(val))? }
    Ok(())
}

/// SinkWriter 硬件编码路径：官方高层封装，内部正确处理异步 MFT 事件协议。
/// 输出写到临时 .h264 文件（MFCreateSinkWriterFromURL 对内存流组合不接受），
/// 由 std::fs 增量读回（NVMe 下 6Mbps 写入开销可忽略）。
pub struct SinkWriterEncoder {
    writer: IMFSinkWriter,
    stream_index: u32,
    next_ts: u64,
    frame_dur: u64,
    total_read: usize,
    reader: Option<std::fs::File>,
    path: std::path::PathBuf,
}

impl SinkWriterEncoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_kbps: u32, path: std::path::PathBuf) -> Result<Self> {
        mf_init();
        // 清掉上一次会话的残留文件
        let _ = std::fs::remove_file(&path);
        unsafe {
            let mut attrs_opt: Option<windows::Win32::Media::MediaFoundation::IMFAttributes> =
                None;
            MFCreateAttributes(&mut attrs_opt, 0)?;
            let attrs = attrs_opt.context("IMFAttributes 为空")?;
            attrs.SetUINT32(&MF_LOW_LATENCY, 1)?;
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            let wide: Vec<u16> = path
                .to_string_lossy()
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let writer: IMFSinkWriter = MFCreateSinkWriterFromURL(
                windows::core::PCWSTR::from_raw(wide.as_ptr()),
                None::<&windows::Win32::Media::MediaFoundation::IMFByteStream>,
                &attrs,
            )
            .context("MFCreateSinkWriterFromURL 失败")?;

            // 输出类型 H264
            let mt_out: IMFMediaType = MFCreateMediaType()?;
            mt_out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            mt_out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            mt_out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_kbps * 1000)?;
            mt_out.SetUINT64(&MF_MT_FRAME_SIZE, pack2(width, height))?;
            mt_out.SetUINT64(&MF_MT_FRAME_RATE, pack2(fps, 1))?;
            mt_out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            let stream_index = writer.AddStream(&mt_out)?;

            // 输入类型 NV12
            let mt_in: IMFMediaType = MFCreateMediaType()?;
            mt_in.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            mt_in.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            mt_in.SetUINT64(&MF_MT_FRAME_SIZE, pack2(width, height))?;
            mt_in.SetUINT64(&MF_MT_FRAME_RATE, pack2(fps, 1))?;
            mt_in.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            writer
                .SetInputMediaType(
                    stream_index,
                    &mt_in,
                    None::<&windows::Win32::Media::MediaFoundation::IMFAttributes>,
                )
                .context("SetInputMediaType 失败")?;
            writer.BeginWriting().context("BeginWriting 失败")?;
            eprintln!("[encode] SinkWriter 硬件编码路径就绪（stream #{stream_index}）");
            Ok(Self {
                writer,
                stream_index,
                next_ts: 0,
                frame_dur: 10_000_000 / fps.max(1) as u64,
                total_read: 0,
                reader: None,
                path,
            })
        }
    }

    /// 喂一帧 NV12，从编码文件增量读回（ts_100ns 携带采集时间）
    pub fn encode(&mut self, nv12: &[u8], ts_us: u64) -> Result<Vec<EncodedPacket>> {
        unsafe {
            let buf: IMFMediaBuffer = MFCreateMemoryBuffer(nv12.len() as u32)?;
            {
                let mut ptr = std::ptr::null_mut::<u8>();
                buf.Lock(&mut ptr, None, None)?;
                std::ptr::copy_nonoverlapping(nv12.as_ptr(), ptr, nv12.len());
                buf.Unlock()?;
            }
            buf.SetCurrentLength(nv12.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime(self.next_ts as i64)?;
            sample.SetSampleDuration(self.frame_dur as i64)?;
            self.next_ts += self.frame_dur;
            self.writer
                .WriteSample(self.stream_index, &sample)
                .context("WriteSample 失败")?;
        }
        // 增量读回文件新增字节
        let mut packets = Vec::new();
        let meta = std::fs::metadata(&self.path).context("读编码文件元数据失败")?;
        let len = meta.len() as usize;
        if len > self.total_read {
            let path = self.path.clone();
            let f = self
                .reader
                .get_or_insert_with(|| std::fs::File::open(&path).expect("打开编码文件失败"));
            use std::io::{Read as _, Seek as _, SeekFrom};
            f.seek(SeekFrom::Start(self.total_read as u64))
                .context("seek 编码文件失败")?;
            let want = len - self.total_read;
            let mut buf = vec![0u8; want];
            f.read_exact(&mut buf).context("读编码文件失败")?;
            self.total_read = len;
            packets.push(EncodedPacket {
                keyframe: is_idr(&buf),
                data: buf,
                ts_100ns: ts_us.saturating_mul(10),
            });
        }
        Ok(packets)
    }
}

fn pack2(a: u32, b: u32) -> u64 {
    ((a as u64) << 32) | b as u64
}

/// 扫描 NAL 判断是否包含 IDR（type==5）
fn is_idr(data: &[u8]) -> bool {
    let mut i = 0;
    while i + 4 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1 {
            if i + 4 < data.len() && (data[i + 4] & 0x1f) == 5 {
                return true;
            }
            i += 4;
        } else {
            i += 1;
        }
    }
    false
}
