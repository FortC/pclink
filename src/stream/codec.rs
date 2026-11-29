//! Native Windows Media Foundation Low-Latency H.264 Encoder & Decoder
//!
//! Zero external DLLs / zero FFmpeg required!
//! - Encoder automatically selects Hardware MFT (NVIDIA NVENC / AMD AMF / Intel QuickSync)
//!   with seamless fallback to Microsoft's built-in multi-threaded H.264 encoder MFT.
//! - Configures `CODECAPI_AVLowLatencyMode = true` + 0 B-frames for sub-15ms LAN game streaming.
//! - Decoder uses Microsoft's built-in H.264 Decoder MFT in low-latency mode outputting NV12.

#[cfg(windows)]
use std::sync::Once;
#[cfg(windows)]
use windows::{
    core::{Interface, GUID, HRESULT, VARIANT},
    Win32::Media::MediaFoundation::{
        eAVEncCommonRateControlMode_LowDelayVBR, eAVEncH264VProfile_Main, ICodecAPI, IMF2DBuffer,
        IMFActivate, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform,
        MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFStartup, MFTEnumEx,
        MFMediaType_Video, MFSampleExtension_CleanPoint, MFVideoFormat_H264, MFVideoFormat_NV12,
        MFVideoInterlace_Progressive, CODECAPI_AVEncCommonMeanBitRate,
        CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
        CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode,
        METransformHaveOutput, METransformNeedInput, MFT_CATEGORY_VIDEO_DECODER,
        MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_HARDWARE,
        MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_FLUSH,
        MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_DATA_BUFFER_INCOMPLETE, MFT_REGISTER_TYPE_INFO,
        MFSTARTUP_NOSOCKET, MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE,
        MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
        MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
        MF_VERSION,
    },
    Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED},
};

#[cfg(windows)]
const MF_E_TRANSFORM_NEED_MORE_INPUT: HRESULT = HRESULT(0xC00D6D72_u32 as i32);
#[cfg(windows)]
const MF_E_TRANSFORM_STREAM_CHANGE: HRESULT = HRESULT(0xC00D6D61_u32 as i32);

#[cfg(windows)]
static MF_INIT: Once = Once::new();

#[cfg(windows)]
pub fn ensure_mf_initialized() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    MF_INIT.call_once(|| unsafe {
        let _ = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET);
    });
}

#[inline]
fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

#[cfg(windows)]
fn set_codec_bool(codec: &ICodecAPI, guid: &GUID, val: bool) {
    unsafe {
        let v = VARIANT::from(val);
        let _ = codec.SetValue(guid, &v);
    }
}

#[cfg(windows)]
fn set_codec_u32(codec: &ICodecAPI, guid: &GUID, val: u32) {
    unsafe {
        let v = VARIANT::from(val);
        let _ = codec.SetValue(guid, &v);
    }
}

#[cfg(windows)]
pub struct H264Encoder {
    mft: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    is_async: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub encoder_name: String,
    frame_idx: u64,
    out_buf_size: u32,
    provides_samples: bool,
}

#[cfg(windows)]
impl H264Encoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_mbps: u32) -> Result<Self, String> {
        ensure_mf_initialized();

        // Try Hardware H.264 MFT first (NVENC / AMD AMF / Intel QSV), then Sync Microsoft H.264 MFT!
        if let Ok(enc) = Self::try_create(width, height, fps, bitrate_mbps, true) {
            return Ok(enc);
        }
        Self::try_create(width, height, fps, bitrate_mbps, false)
    }

    fn try_create(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_mbps: u32,
        prefer_hardware: bool,
    ) -> Result<Self, String> {
        unsafe {
            let in_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_NV12,
            };
            let out_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_H264,
            };
            let flags: MFT_ENUM_FLAG = if prefer_hardware {
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER
            } else {
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER
            };

            let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                Some(&in_info),
                Some(&out_info),
                &mut activates_ptr,
                &mut count,
            )
            .map_err(|e| format!("MFTEnumEx 编码器枚举失败: {:?}", e))?;

            if count == 0 || activates_ptr.is_null() {
                return Err("未找到匹配的 H.264 编码器".to_string());
            }

            let slice = std::slice::from_raw_parts(activates_ptr, count as usize);
            let mut last_err = String::from("编码器初始化失败");

            for act_opt in slice {
                let Some(act) = act_opt else { continue };
                match Self::init_from_activate(act, width, height, fps, bitrate_mbps, prefer_hardware)
                {
                    Ok(enc) => {
                        for a in slice {
                            drop(a.clone());
                        }
                        CoTaskMemFree(Some(activates_ptr as *const _));
                        return Ok(enc);
                    }
                    Err(e) => {
                        last_err = e;
                    }
                }
            }

            CoTaskMemFree(Some(activates_ptr as *const _));
            Err(last_err)
        }
    }

    unsafe fn init_from_activate(
        act: &IMFActivate,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_mbps: u32,
        is_hw: bool,
    ) -> Result<Self, String> {
        let mft: IMFTransform = act
            .ActivateObject()
            .map_err(|e| format!("ActivateObject 失败: {:?}", e))?;

        let mut is_async = false;
        let mut event_gen = None;
        if let Ok(attrs) = mft.GetAttributes() {
            if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
                is_async = true;
                event_gen = mft.cast::<IMFMediaEventGenerator>().ok();
            }
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
        }

        let bitrate_bps = bitrate_mbps.clamp(2, 60) * 1_000_000;

        // Configure ICodecAPI for zero-reorder low-latency game streaming
        if let Ok(codec) = mft.cast::<ICodecAPI>() {
            set_codec_bool(&codec, &CODECAPI_AVLowLatencyMode, true);
            set_codec_u32(
                &codec,
                &CODECAPI_AVEncCommonRateControlMode,
                eAVEncCommonRateControlMode_LowDelayVBR.0 as u32,
            );
            set_codec_u32(&codec, &CODECAPI_AVEncCommonMeanBitRate, bitrate_bps);
            set_codec_u32(&codec, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
            set_codec_u32(&codec, &CODECAPI_AVEncMPVGOPSize, fps * 2);
        }

        // 1. Set Output H.264 MediaType
        let out_type: IMFMediaType = MFCreateMediaType().map_err(|e| format!("{:?}", e))?;
        out_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("{:?}", e))?;
        out_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
            .map_err(|e| format!("{:?}", e))?;
        out_type
            .SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)
            .map_err(|e| format!("{:?}", e))?;
        out_type
            .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))
            .map_err(|e| format!("{:?}", e))?;
        out_type
            .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))
            .map_err(|e| format!("{:?}", e))?;
        out_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| format!("{:?}", e))?;
        let _ = out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32);
        mft.SetOutputType(0, &out_type, 0)
            .map_err(|e| format!("SetOutputType(H264) 失败: {:?}", e))?;

        // 2. Set Input NV12 MediaType
        let in_type: IMFMediaType = MFCreateMediaType().map_err(|e| format!("{:?}", e))?;
        in_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("{:?}", e))?;
        in_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(|e| format!("{:?}", e))?;
        in_type
            .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))
            .map_err(|e| format!("{:?}", e))?;
        in_type
            .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))
            .map_err(|e| format!("{:?}", e))?;
        in_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| format!("{:?}", e))?;
        mft.SetInputType(0, &in_type, 0)
            .map_err(|e| format!("SetInputType(NV12) 失败: {:?}", e))?;

        let stream_info = mft.GetOutputStreamInfo(0).unwrap_or_default();
        let provides_samples = (stream_info.dwFlags & 0x100) != 0 || (stream_info.dwFlags & 0x200) != 0;
        let out_buf_size = stream_info.cbSize.max(512 * 1024);

        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
            .map_err(|e| format!("BEGIN_STREAMING 失败: {:?}", e))?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
            .map_err(|e| format!("START_OF_STREAM 失败: {:?}", e))?;

        let encoder_name = if is_hw {
            "GPU 硬件 H.264 编码".to_string()
        } else {
            "CPU 多线程 H.264 编码".to_string()
        };

        Ok(Self {
            mft,
            event_gen,
            is_async,
            width,
            height,
            fps,
            encoder_name,
            frame_idx: 0,
            out_buf_size,
            provides_samples,
        })
    }

    pub fn force_keyframe(&self) {
        if let Ok(codec) = self.mft.cast::<ICodecAPI>() {
            set_codec_u32(&codec, &CODECAPI_AVEncVideoForceKeyFrame, 1);
        }
    }

    /// Encodes one tightly-packed NV12 frame into H.264 Annex-B NAL bytes + `is_keyframe`.
    pub fn encode(&mut self, nv12: &[u8]) -> Result<Option<(Vec<u8>, bool)>, String> {
        unsafe {
            let expected = (self.width as usize * self.height as usize * 3) / 2;
            if nv12.len() < expected {
                return Err("NV12 帧大小不足".to_string());
            }

            let sample: IMFSample = MFCreateSample().map_err(|e| format!("{:?}", e))?;
            let buf = MFCreateMemoryBuffer(expected as u32).map_err(|e| format!("{:?}", e))?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None)
                .map_err(|e| format!("{:?}", e))?;
            std::ptr::copy_nonoverlapping(nv12.as_ptr(), ptr, expected);
            let _ = buf.Unlock();
            buf.SetCurrentLength(expected as u32)
                .map_err(|e| format!("{:?}", e))?;
            sample.AddBuffer(&buf).map_err(|e| format!("{:?}", e))?;

            let dur_100ns = (10_000_000u64 / self.fps.max(1) as u64) as i64;
            let pts = (self.frame_idx as i64) * dur_100ns;
            let _ = sample.SetSampleTime(pts);
            let _ = sample.SetSampleDuration(dur_100ns);
            self.frame_idx += 1;

            if self.is_async {
                let Some(ref evgen) = self.event_gen else {
                    return Err("异步编码器缺少事件生成器".to_string());
                };
                // Wait for METransformNeedInput, feed sample, then drain METransformHaveOutput
                let mut fed = false;
                let mut out_frame: Option<(Vec<u8>, bool)> = None;
                for _ in 0..8 {
                    let ev = evgen
                        .GetEvent(Default::default())
                        .map_err(|e| format!("Async GetEvent 失败: {:?}", e))?;
                    let ev_type = ev.GetType().unwrap_or(0);
                    if ev_type == METransformNeedInput.0 as u32 && !fed {
                        self.mft
                            .ProcessInput(0, &sample, 0)
                            .map_err(|e| format!("Async ProcessInput 失败: {:?}", e))?;
                        fed = true;
                    } else if ev_type == METransformHaveOutput.0 as u32 {
                        if let Some(pkt) = self.pull_output_sample()? {
                            out_frame = Some(pkt);
                        }
                        if fed {
                            break;
                        }
                    } else if fed && out_frame.is_some() {
                        break;
                    }
                }
                Ok(out_frame)
            } else {
                self.mft
                    .ProcessInput(0, &sample, 0)
                    .map_err(|e| format!("ProcessInput 失败: {:?}", e))?;
                self.pull_output_sample()
            }
        }
    }

    unsafe fn pull_output_sample(&self) -> Result<Option<(Vec<u8>, bool)>, String> {
        let out_sample = if self.provides_samples {
            None
        } else {
            let s = MFCreateSample().map_err(|e| format!("{:?}", e))?;
            let b = MFCreateMemoryBuffer(self.out_buf_size).map_err(|e| format!("{:?}", e))?;
            s.AddBuffer(&b).map_err(|e| format!("{:?}", e))?;
            Some(s)
        };

        let mut out_data = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(out_sample),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        };
        let mut status = 0u32;
        let res = self.mft.ProcessOutput(0, std::slice::from_mut(&mut out_data), &mut status);

        let sample_opt = std::mem::ManuallyDrop::into_inner(out_data.pSample);
        let _events = std::mem::ManuallyDrop::into_inner(out_data.pEvents);

        match res {
            Ok(()) => {
                let Some(s) = sample_opt else {
                    return Ok(None);
                };
                let is_key = s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
                let mbuf = s
                    .ConvertToContiguousBuffer()
                    .map_err(|e| format!("ConvertToContiguousBuffer 失败: {:?}", e))?;
                let mut ptr: *mut u8 = std::ptr::null_mut();
                let mut cur_len = 0u32;
                mbuf.Lock(&mut ptr, None, Some(&mut cur_len))
                    .map_err(|e| format!("{:?}", e))?;
                let bytes = std::slice::from_raw_parts(ptr, cur_len as usize).to_vec();
                let _ = mbuf.Unlock();
                Ok(Some((bytes, is_key)))
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
            Err(e) => Err(format!("ProcessOutput 失败: {:?}", e)),
        }
    }
}

#[cfg(windows)]
pub struct H264Decoder {
    mft: IMFTransform,
    pub width: u32,
    pub height: u32,
    stride: i32,
    out_buf_size: u32,
    provides_samples: bool,
}

#[cfg(windows)]
impl H264Decoder {
    pub fn new(width: u32, height: u32) -> Result<Self, String> {
        ensure_mf_initialized();
        unsafe {
            let in_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_H264,
            };
            let out_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_NV12,
            };

            let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_DECODER,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&in_info),
                Some(&out_info),
                &mut activates_ptr,
                &mut count,
            )
            .map_err(|e| format!("MFTEnumEx 解码器失败: {:?}", e))?;

            if count == 0 || activates_ptr.is_null() {
                return Err("未找到系统 H.264 解码器".to_string());
            }

            let slice = std::slice::from_raw_parts(activates_ptr, count as usize);
            let act = slice
                .iter()
                .find_map(|a| a.as_ref())
                .ok_or("解码器 Activate 为空")?;
            let mft: IMFTransform = act
                .ActivateObject()
                .map_err(|e| format!("激活 H.264 解码器失败: {:?}", e))?;
            CoTaskMemFree(Some(activates_ptr as *const _));

            // Enable TRUE low-latency zero-reorder decode mode!
            if let Ok(attrs) = mft.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            if let Ok(codec) = mft.cast::<ICodecAPI>() {
                set_codec_bool(&codec, &CODECAPI_AVLowLatencyMode, true);
            }

            let in_type: IMFMediaType = MFCreateMediaType().map_err(|e| format!("{:?}", e))?;
            in_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| format!("{:?}", e))?;
            in_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .map_err(|e| format!("{:?}", e))?;
            in_type
                .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))
                .map_err(|e| format!("{:?}", e))?;
            mft.SetInputType(0, &in_type, 0)
                .map_err(|e| format!("Decoder SetInputType 失败: {:?}", e))?;

            let mut dec = Self {
                mft,
                width,
                height,
                stride: width as i32,
                out_buf_size: (width * height * 3) / 2,
                provides_samples: false,
            };
            dec.select_nv12_output_type()?;

            dec.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| format!("{:?}", e))?;
            dec.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| format!("{:?}", e))?;

            Ok(dec)
        }
    }

    unsafe fn select_nv12_output_type(&mut self) -> Result<(), String> {
        for idx in 0..32u32 {
            let Ok(mt) = self.mft.GetOutputAvailableType(0, idx) else {
                break;
            };
            if let Ok(sub) = mt.GetGUID(&MF_MT_SUBTYPE) {
                if sub == MFVideoFormat_NV12 {
                    self.mft
                        .SetOutputType(0, &mt, 0)
                        .map_err(|e| format!("Decoder SetOutputType(NV12) 失败: {:?}", e))?;
                    if let Ok(packed_sz) = mt.GetUINT64(&MF_MT_FRAME_SIZE) {
                        let w = (packed_sz >> 32) as u32;
                        let h = (packed_sz & 0xFFFF_FFFF) as u32;
                        if w > 0 && h > 0 {
                            self.width = w;
                            self.height = h;
                        }
                    }
                    self.stride = mt
                        .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                        .map(|v| v as i32)
                        .unwrap_or(self.width as i32)
                        .abs()
                        .max(self.width as i32);

                    let info = self.mft.GetOutputStreamInfo(0).unwrap_or_default();
                    self.provides_samples = (info.dwFlags & 0x100) != 0 || (info.dwFlags & 0x200) != 0;
                    self.out_buf_size = info
                        .cbSize
                        .max((self.stride as u32 * self.height * 3) / 2);
                    return Ok(());
                }
            }
        }
        Err("解码器不支持 NV12 输出格式".to_string())
    }

    pub fn flush(&self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }

    /// Feeds one H.264 Annex-B frame and returns tightly-packed NV12 `(width, height, bytes)`.
    pub fn decode(&mut self, nal_bytes: &[u8], out_nv12: &mut Vec<u8>) -> Result<Option<(u32, u32)>, String> {
        unsafe {
            let sample = MFCreateSample().map_err(|e| format!("{:?}", e))?;
            let buf = MFCreateMemoryBuffer(nal_bytes.len() as u32).map_err(|e| format!("{:?}", e))?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None)
                .map_err(|e| format!("{:?}", e))?;
            std::ptr::copy_nonoverlapping(nal_bytes.as_ptr(), ptr, nal_bytes.len());
            let _ = buf.Unlock();
            buf.SetCurrentLength(nal_bytes.len() as u32)
                .map_err(|e| format!("{:?}", e))?;
            sample.AddBuffer(&buf).map_err(|e| format!("{:?}", e))?;

            if let Err(e) = self.mft.ProcessInput(0, &sample, 0) {
                if e.code() != MF_E_TRANSFORM_NEED_MORE_INPUT {
                    // Drain any stale output and retry once
                    let _ = self.drain_one(out_nv12);
                    self.mft
                        .ProcessInput(0, &sample, 0)
                        .map_err(|e2| format!("Decoder ProcessInput 失败: {:?}", e2))?;
                }
            }

            let mut got = None;
            for _ in 0..4 {
                match self.drain_one(out_nv12)? {
                    DrainStatus::Frame(w, h) => {
                        got = Some((w, h));
                    }
                    DrainStatus::StreamChanged => continue,
                    DrainStatus::NeedMoreInput => break,
                }
            }
            Ok(got)
        }
    }

    unsafe fn drain_one(&mut self, out_nv12: &mut Vec<u8>) -> Result<DrainStatus, String> {
        let out_sample = if self.provides_samples {
            None
        } else {
            let s = MFCreateSample().map_err(|e| format!("{:?}", e))?;
            let b = MFCreateMemoryBuffer(self.out_buf_size).map_err(|e| format!("{:?}", e))?;
            s.AddBuffer(&b).map_err(|e| format!("{:?}", e))?;
            Some(s)
        };

        let mut out_data = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(out_sample),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        };
        let mut status = 0u32;
        let res = self
            .mft
            .ProcessOutput(0, std::slice::from_mut(&mut out_data), &mut status);

        let sample_opt = std::mem::ManuallyDrop::into_inner(out_data.pSample);
        let _events = std::mem::ManuallyDrop::into_inner(out_data.pEvents);
        let incomplete = (out_data.dwStatus & (MFT_OUTPUT_DATA_BUFFER_INCOMPLETE.0 as u32)) != 0;

        match res {
            Ok(()) => {
                let Some(s) = sample_opt else {
                    return Ok(DrainStatus::NeedMoreInput);
                };
                let mbuf = s
                    .ConvertToContiguousBuffer()
                    .map_err(|e| format!("{:?}", e))?;

                let w = self.width as usize;
                let h = self.height as usize;
                let total_rows = h + h / 2;
                let needed = w * total_rows;
                if out_nv12.len() != needed {
                    out_nv12.resize(needed, 128);
                }

                if let Ok(buf2d) = mbuf.cast::<IMF2DBuffer>() {
                    let mut scan0: *mut u8 = std::ptr::null_mut();
                    let mut pitch = 0i32;
                    if buf2d.Lock2D(&mut scan0, &mut pitch).is_ok() {
                        let p = pitch.unsigned_abs() as usize;
                        for row in 0..total_rows {
                            std::ptr::copy_nonoverlapping(
                                scan0.add(row * p),
                                out_nv12.as_mut_ptr().add(row * w),
                                w,
                            );
                        }
                        let _ = buf2d.Unlock2D();
                        let _ = incomplete;
                        return Ok(DrainStatus::Frame(self.width, self.height));
                    }
                }

                let mut ptr: *mut u8 = std::ptr::null_mut();
                let mut cur_len = 0u32;
                mbuf.Lock(&mut ptr, None, Some(&mut cur_len))
                    .map_err(|e| format!("{:?}", e))?;
                let p = (self.stride as usize).max(w);
                if p == w && cur_len as usize >= needed {
                    std::ptr::copy_nonoverlapping(ptr, out_nv12.as_mut_ptr(), needed);
                } else if cur_len as usize >= p * total_rows {
                    for row in 0..total_rows {
                        std::ptr::copy_nonoverlapping(
                            ptr.add(row * p),
                            out_nv12.as_mut_ptr().add(row * w),
                            w,
                        );
                    }
                }
                let _ = mbuf.Unlock();
                Ok(DrainStatus::Frame(self.width, self.height))
            }
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                self.select_nv12_output_type()?;
                Ok(DrainStatus::StreamChanged)
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(DrainStatus::NeedMoreInput),
            Err(e) => Err(format!("Decoder ProcessOutput 失败: {:?}", e)),
        }
    }
}

#[cfg(windows)]
enum DrainStatus {
    Frame(u32, u32),
    StreamChanged,
    NeedMoreInput,
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn test_mf_h264_encode_decode_roundtrip() {
        let w = 640u32;
        let h = 360u32;
        let mut enc = H264Encoder::new(w, h, 60, 8).expect("create H.264 encoder");
        let mut dec = H264Decoder::new(w, h).expect("create H.264 decoder");

        let y_size = (w * h) as usize;
        let uv_size = y_size / 2;
        let mut frame = vec![0u8; y_size + uv_size];
        // Bright synthetic NV12 test pattern
        for y in 0..h as usize {
            for x in 0..w as usize {
                frame[y * w as usize + x] = ((x + y) % 200 + 25) as u8;
            }
        }
        frame[y_size..].fill(128);

        let mut decoded = Vec::new();
        let mut got_decoded = false;
        enc.force_keyframe();
        for _ in 0..5 {
            if let Ok(Some((nal, _is_key))) = enc.encode(&frame) {
                assert!(!nal.is_empty());
                if let Ok(Some((dw, dh))) = dec.decode(&nal, &mut decoded) {
                    // H.264 decoder pads dimensions up to 16px macroblock multiples (e.g. 360 -> 368)
                    let aligned_w = (w + 15) & !15;
                    let aligned_h = (h + 15) & !15;
                    assert!(dw >= w && dw <= aligned_w);
                    assert!(dh >= h && dh <= aligned_h);
                    assert_eq!(decoded.len(), (dw as usize * dh as usize * 3) / 2);
                    println!(
                        "H264 roundtrip OK: encoder='{}', input={}x{}, decoded={}x{}, nal={}B",
                        enc.encoder_name, w, h, dw, dh, nal.len()
                    );
                    got_decoded = true;
                    break;
                }
            }
        }
        assert!(got_decoded, "H.264 roundtrip should decode at least one frame");
    }
}
