// Copyright 2025 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Weak,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use cxx::SharedPtr;
use tokio::time::interval;
use webrtc_sys::{video_frame as vf_sys, video_frame::ffi::VideoRotation, video_track as vt_sys};

use crate::{
    native::packet_trailer::PacketTrailerHandler,
    processor_cell::{ensure_init, Detach, ProcessorCell},
    video_frame::{EncodedVideoFrame, I420Buffer, NV12Buffer, VideoBuffer, VideoFrame},
    video_processor::VideoTrackProcessor,
    video_source::{EncodedRateControl, VideoResolution},
};

impl From<vt_sys::ffi::VideoResolution> for VideoResolution {
    fn from(res: vt_sys::ffi::VideoResolution) -> Self {
        Self { width: res.width, height: res.height }
    }
}

impl From<VideoResolution> for vt_sys::ffi::VideoResolution {
    fn from(res: VideoResolution) -> Self {
        Self { width: res.width, height: res.height }
    }
}

struct VideoProcessorSlot {
    processor: Box<dyn VideoTrackProcessor>,
    dims: Option<(u32, u32)>,
}

impl VideoProcessorSlot {
    fn ensure_init(&mut self, dims: (u32, u32)) -> bool {
        let Self { processor, dims: current } = self;
        ensure_init(current, dims, || processor.init(dims.0, dims.1))
    }
}

impl Detach for VideoProcessorSlot {
    fn detach(&mut self) {
        self.processor.destroy();
    }
}

#[derive(Clone)]
pub struct NativeVideoSource {
    sys_handle: SharedPtr<vt_sys::ffi::VideoTrackSource>,
    captured_frames: Arc<AtomicUsize>,
    processor: Arc<ProcessorCell<VideoProcessorSlot>>,
}

/// Converts a captured buffer for a processor, or returns `None` if that fails, e.g. because a DMA
/// buffer cannot be mapped.
fn convert_to_i420(buffer: &dyn VideoBuffer) -> Option<I420Buffer> {
    let i420 = buffer.to_i420();
    if i420.handle.is_null() {
        log::warn!("video track processor skipped: I420 conversion failed");
        return None;
    }
    Some(i420)
}

fn keepalive_should_continue(captured_frames: &Weak<AtomicUsize>) -> bool {
    captured_frames
        .upgrade()
        .is_some_and(|captured_frames| captured_frames.load(Ordering::Relaxed) == 0)
}

async fn raw_keepalive_task(
    resolution: VideoResolution,
    captured_frames: Weak<AtomicUsize>,
    sys_handle: SharedPtr<vt_sys::ffi::VideoTrackSource>,
) {
    if !keepalive_should_continue(&captured_frames) {
        return;
    }

    // This buffer reaches the encoder without any plane ever being
    // written, so it must be black-initialized: `I420Buffer::new`
    // leaves the pixel data uninitialized and would leak recycled
    // heap memory to subscribers in the first keyframes.
    let i420 = I420Buffer::new_black(resolution.width, resolution.height);
    let mut interval = interval(Duration::from_millis(100)); // 10 fps

    loop {
        interval.tick().await;

        if !keepalive_should_continue(&captured_frames) {
            break;
        }

        let mut builder = vf_sys::ffi::new_video_frame_builder();
        builder.pin_mut().set_rotation(VideoRotation::VideoRotation0);
        builder.pin_mut().set_video_frame_buffer(i420.as_ref().sys_handle());

        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        builder.pin_mut().set_timestamp_us(now.as_micros() as i64);

        sys_handle.on_captured_frame(
            &builder.pin_mut().build(),
            &vt_sys::ffi::FrameMetadata {
                has_packet_trailer: false,
                user_timestamp: 0,
                frame_id: 0,
                user_data: Vec::new(),
            },
        );
    }
}

impl NativeVideoSource {
    pub fn new(resolution: VideoResolution, is_screencast: bool) -> NativeVideoSource {
        Self::new_inner(resolution, is_screencast, true)
    }

    /// Creates a source for pre-encoded access units.
    ///
    /// Unlike [`NativeVideoSource::new`], no raw black-frame keepalive is
    /// injected before the first capture: raw frames would start a real
    /// encoder on a sender meant for the pass-through encoder and corrupt
    /// the encoded stream.
    pub fn new_encoded(resolution: VideoResolution) -> NativeVideoSource {
        Self::new_inner(resolution, false, false)
    }

    fn new_inner(
        resolution: VideoResolution,
        is_screencast: bool,
        raw_keepalive: bool,
    ) -> NativeVideoSource {
        let source = Self {
            sys_handle: vt_sys::ffi::new_video_track_source(
                &vt_sys::ffi::VideoResolution::from(resolution.clone()),
                is_screencast,
            ),
            captured_frames: Arc::new(AtomicUsize::new(0)),
            processor: Arc::new(ProcessorCell::new()),
        };

        if raw_keepalive {
            let captured_frames = Arc::downgrade(&source.captured_frames);
            let sys_handle = source.sys_handle.clone();
            let _keepalive_task =
                tokio::spawn(raw_keepalive_task(resolution, captured_frames, sys_handle));
        }

        source
    }

    pub fn sys_handle(&self) -> SharedPtr<vt_sys::ffi::VideoTrackSource> {
        self.sys_handle.clone()
    }

    /// Attach, replace, or remove a frame processor on this video source.
    ///
    /// Any previously attached processor has [`VideoTrackProcessor::destroy`] called
    /// after releasing the internal lock.
    ///
    /// The processor may call this from its own callbacks; the change then takes effect
    /// when the callback returns. A call from another thread waits for a running callback.
    pub fn set_processor(&self, processor: Option<Box<dyn VideoTrackProcessor>>) {
        self.processor
            .replace(processor.map(|processor| VideoProcessorSlot { processor, dims: None }));
    }

    /// Remove any attached frame processor.
    pub fn clear_processor(&self) {
        self.set_processor(None);
    }

    /// Returns `false` if the frame was dropped by the adapter (e.g. due to
    /// resolution/frame-rate adaptation) instead of being forwarded.
    pub fn capture_frame<T: AsRef<dyn VideoBuffer>>(&self, frame: &VideoFrame<T>) -> bool {
        let capture_ts = if frame.timestamp_us == 0 {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            now.as_micros() as i64
        } else {
            frame.timestamp_us
        };

        let mut builder = vf_sys::ffi::new_video_frame_builder();

        enum ProcessedOut {
            I420(VideoFrame<I420Buffer>),
            Nv12(VideoFrame<NV12Buffer>),
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            Native(VideoFrame<crate::video_frame::native::NativeBuffer>),
        }

        let processed_frame = self
            .processor
            .run(|slot, is_attached| {
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                let cvpb_native = if slot.processor.supports_cv_pixel_buffer() {
                    frame.buffer.as_ref().as_native().filter(|n| !n.get_cv_pixel_buffer().is_null())
                } else {
                    None
                };
                #[cfg(not(any(target_os = "macos", target_os = "ios")))]
                let cvpb_native: Option<&crate::video_frame::native::NativeBuffer> = None;

                if let Some(native) = cvpb_native {
                    #[cfg(any(target_os = "macos", target_os = "ios"))]
                    {
                        let dims = (native.width(), native.height());
                        let init_ok = slot.ensure_init(dims) && is_attached();
                        if init_ok {
                            let input = VideoFrame {
                                rotation: frame.rotation,
                                timestamp_us: capture_ts,
                                buffer: native,
                                frame_metadata: frame.frame_metadata.clone(),
                            };
                            match slot.processor.process_cv_pixel_buffer(input) {
                                Ok(Some(out)) => Some(ProcessedOut::Native(out)),
                                Ok(None) => None,
                                Err(e) => {
                                    log::warn!("video track processor cvpb failed: {e}");
                                    None
                                }
                            }
                        } else {
                            None
                        }
                    }
                    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
                    {
                        let _ = native;
                        None
                    }
                } else if slot.processor.supports_nv12() {
                    if let Some(nv12) = frame.buffer.as_ref().as_nv12() {
                        let dims = (nv12.width(), nv12.height());
                        let init_ok = slot.ensure_init(dims) && is_attached();
                        if init_ok {
                            let input = VideoFrame {
                                rotation: frame.rotation,
                                timestamp_us: capture_ts,
                                buffer: nv12,
                                frame_metadata: frame.frame_metadata.clone(),
                            };
                            match slot.processor.process_nv12(input) {
                                Ok(Some(out)) => Some(ProcessedOut::Nv12(out)),
                                Ok(None) => None,
                                Err(e) => {
                                    log::warn!("video track processor nv12 failed: {e}");
                                    None
                                }
                            }
                        } else {
                            None
                        }
                    } else {
                        let i420 = convert_to_i420(frame.buffer.as_ref())?;
                        let dims = (i420.width(), i420.height());
                        let init_ok = slot.ensure_init(dims) && is_attached();
                        if init_ok {
                            let input = VideoFrame {
                                rotation: frame.rotation,
                                timestamp_us: capture_ts,
                                buffer: i420,
                                frame_metadata: frame.frame_metadata.clone(),
                            };
                            match slot.processor.process(input) {
                                Ok(out) => Some(ProcessedOut::I420(out)),
                                Err(e) => {
                                    log::warn!("video track processor failed: {e}");
                                    None
                                }
                            }
                        } else {
                            None
                        }
                    }
                } else {
                    let i420 = convert_to_i420(frame.buffer.as_ref())?;
                    let dims = (i420.width(), i420.height());
                    let init_ok = slot.ensure_init(dims) && is_attached();
                    if init_ok {
                        let input = VideoFrame {
                            rotation: frame.rotation,
                            timestamp_us: capture_ts,
                            buffer: i420,
                            frame_metadata: frame.frame_metadata.clone(),
                        };
                        match slot.processor.process(input) {
                            Ok(out) => Some(ProcessedOut::I420(out)),
                            Err(e) => {
                                log::warn!("video track processor failed: {e}");
                                None
                            }
                        }
                    } else {
                        None
                    }
                }
            })
            .flatten();

        let (has_trailer, user_ts, fid, user_data) = match processed_frame {
            Some(ProcessedOut::I420(ref out)) => {
                builder.pin_mut().set_rotation(out.rotation.into());
                builder.pin_mut().set_video_frame_buffer(out.buffer.as_ref().sys_handle());
                builder.pin_mut().set_timestamp_us(if out.timestamp_us == 0 {
                    capture_ts
                } else {
                    out.timestamp_us
                });
                match &out.frame_metadata {
                    Some(meta) => (
                        true,
                        meta.user_timestamp.unwrap_or(0),
                        meta.frame_id.unwrap_or(0),
                        meta.user_data.clone().unwrap_or_default(),
                    ),
                    None => (false, 0, 0, Vec::new()),
                }
            }
            Some(ProcessedOut::Nv12(ref out)) => {
                builder.pin_mut().set_rotation(out.rotation.into());
                builder.pin_mut().set_video_frame_buffer(out.buffer.as_ref().sys_handle());
                builder.pin_mut().set_timestamp_us(if out.timestamp_us == 0 {
                    capture_ts
                } else {
                    out.timestamp_us
                });
                match &out.frame_metadata {
                    Some(meta) => (
                        true,
                        meta.user_timestamp.unwrap_or(0),
                        meta.frame_id.unwrap_or(0),
                        meta.user_data.clone().unwrap_or_default(),
                    ),
                    None => (false, 0, 0, Vec::new()),
                }
            }
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            Some(ProcessedOut::Native(ref out)) => {
                builder.pin_mut().set_rotation(out.rotation.into());
                builder.pin_mut().set_video_frame_buffer(out.buffer.as_ref().sys_handle());
                builder.pin_mut().set_timestamp_us(if out.timestamp_us == 0 {
                    capture_ts
                } else {
                    out.timestamp_us
                });
                match &out.frame_metadata {
                    Some(meta) => (
                        true,
                        meta.user_timestamp.unwrap_or(0),
                        meta.frame_id.unwrap_or(0),
                        meta.user_data.clone().unwrap_or_default(),
                    ),
                    None => (false, 0, 0, Vec::new()),
                }
            }
            None => {
                builder.pin_mut().set_rotation(frame.rotation.into());
                builder.pin_mut().set_video_frame_buffer(frame.buffer.as_ref().sys_handle());
                builder.pin_mut().set_timestamp_us(capture_ts);
                match &frame.frame_metadata {
                    Some(meta) => (
                        true,
                        meta.user_timestamp.unwrap_or(0),
                        meta.frame_id.unwrap_or(0),
                        meta.user_data.clone().unwrap_or_default(),
                    ),
                    None => (false, 0, 0, Vec::new()),
                }
            }
        };

        self.captured_frames.fetch_add(1, Ordering::Relaxed);

        self.sys_handle.on_captured_frame(
            &builder.pin_mut().build(),
            &vt_sys::ffi::FrameMetadata {
                has_packet_trailer: has_trailer,
                user_timestamp: user_ts,
                frame_id: fid,
                user_data,
            },
        )
    }

    pub fn capture_encoded_frame(&self, frame: &EncodedVideoFrame<'_>) -> bool {
        let (has_trailer, user_ts, fid, user_data) = match &frame.frame_metadata {
            Some(meta) => (
                true,
                meta.user_timestamp.unwrap_or(0),
                meta.frame_id.unwrap_or(0),
                meta.user_data.clone().unwrap_or_default(),
            ),
            None => (false, 0, 0, Vec::new()),
        };

        let capture_ts = if frame.timestamp_us == 0 {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            now.as_micros() as i64
        } else {
            frame.timestamp_us
        };

        self.captured_frames.fetch_add(1, Ordering::Relaxed);
        self.sys_handle.capture_encoded_frame(
            frame.resolution.width as i32,
            frame.resolution.height as i32,
            &vt_sys::ffi::EncodedVideoFrameData {
                codec: frame.codec.into(),
                frame_type: frame.frame_type.into(),
                timestamp_us: capture_ts,
            },
            frame.payload,
            &vt_sys::ffi::FrameMetadata {
                has_packet_trailer: has_trailer,
                user_timestamp: user_ts,
                frame_id: fid,
                user_data,
            },
        )
    }

    /// Returns and clears the pending keyframe request raised by the
    /// pass-through encoder (PLI/FIR or reconfiguration). Poll from the
    /// capture loop and forward the request to the upstream encoder.
    pub fn take_keyframe_request(&self) -> bool {
        self.sys_handle.take_keyframe_request()
    }

    /// Returns and clears the pending rate-control target raised by the
    /// pass-through encoder.
    pub fn take_rate_control_request(&self) -> Option<EncodedRateControl> {
        let request = self.sys_handle.take_rate_control_request();
        request.has_request.then_some(EncodedRateControl {
            target_bitrate_bps: request.target_bitrate_bps,
            framerate_fps: request.framerate_fps,
        })
    }

    /// Set the packet trailer handler used by this source.
    ///
    /// When set, any frame captured with a `user_timestamp` value will
    /// automatically have its timestamp stored in the handler so the
    /// `PacketTrailerTransformer` can embed it into the encoded frame.
    /// The handler is set on the C++ VideoTrackSource so it has access to
    /// the TimestampAligner-adjusted capture timestamp for correct keying.
    pub fn set_packet_trailer_handler(&self, handler: PacketTrailerHandler) {
        self.sys_handle.set_packet_trailer_handler(handler.sys_handle());
    }

    pub fn video_resolution(&self) -> VideoResolution {
        self.sys_handle.video_resolution().into()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Weak,
    };
    use std::time::Duration;

    use super::{keepalive_should_continue, raw_keepalive_task, NativeVideoSource};
    use crate::video_frame::{I420Buffer, VideoFrame, VideoRotation};
    use crate::video_processor::VideoTrackProcessor;
    use crate::video_source::VideoResolution;

    #[test]
    fn keepalive_continues_before_first_capture() {
        let captured_frames = Arc::new(AtomicUsize::new(0));

        assert!(keepalive_should_continue(&Arc::downgrade(&captured_frames)));
    }

    #[test]
    fn keepalive_stops_after_first_capture() {
        let captured_frames = Arc::new(AtomicUsize::new(0));
        let weak_captured_frames = Arc::downgrade(&captured_frames);
        captured_frames.fetch_add(1, Ordering::Relaxed);

        assert!(!keepalive_should_continue(&weak_captured_frames));
    }

    #[test]
    fn keepalive_stops_when_source_is_dropped() {
        let weak_captured_frames = {
            let captured_frames = Arc::new(AtomicUsize::new(0));
            Arc::downgrade(&captured_frames)
        };

        assert!(!keepalive_should_continue(&weak_captured_frames));
    }

    #[tokio::test]
    async fn keepalive_task_does_not_keep_capture_state_alive() {
        let source = NativeVideoSource::new(VideoResolution { width: 16, height: 16 }, false);
        let captured_frames = Arc::downgrade(&source.captured_frames);

        tokio::task::yield_now().await;
        drop(source);

        assert!(captured_frames.upgrade().is_none());
    }

    #[tokio::test]
    async fn keepalive_task_releases_native_source_after_drop() {
        let resolution = VideoResolution { width: 16, height: 16 };
        let source = NativeVideoSource::new_inner(resolution.clone(), false, false);
        let keepalive_task = tokio::spawn(raw_keepalive_task(
            resolution,
            Arc::downgrade(&source.captured_frames),
            source.sys_handle.clone(),
        ));

        tokio::task::yield_now().await;
        drop(source);

        tokio::time::timeout(Duration::from_secs(1), keepalive_task)
            .await
            .expect("keepalive task retained its resources after the source was dropped")
            .expect("keepalive task panicked");
    }

    #[tokio::test]
    async fn video_processor_runs_and_reinitializes_on_resize() {
        use parking_lot::Mutex;

        struct TestProc {
            inits: Arc<Mutex<Vec<(u32, u32)>>>,
            destroyed: Arc<AtomicUsize>,
        }
        impl VideoTrackProcessor for TestProc {
            fn init(&mut self, w: u32, h: u32) -> Result<(), String> {
                self.inits.lock().push((w, h));
                Ok(())
            }
            fn process(
                &mut self,
                mut frame: VideoFrame<I420Buffer>,
            ) -> Result<VideoFrame<I420Buffer>, String> {
                let (y, _, _) = frame.buffer.data_mut();
                y.fill(200);
                Ok(frame)
            }
            fn destroy(&mut self) {
                self.destroyed.fetch_add(1, Ordering::Relaxed);
            }
        }

        let inits = Arc::new(Mutex::new(Vec::new()));
        let destroyed = Arc::new(AtomicUsize::new(0));
        let source =
            NativeVideoSource::new_inner(VideoResolution { width: 16, height: 16 }, false, false);
        source.set_processor(Some(Box::new(TestProc {
            inits: inits.clone(),
            destroyed: destroyed.clone(),
        })));

        let f1 = VideoFrame {
            rotation: VideoRotation::VideoRotation0,
            timestamp_us: 1,
            buffer: I420Buffer::new_black(16, 16),
            frame_metadata: None,
        };
        source.capture_frame(&f1);
        let f2 = VideoFrame {
            rotation: VideoRotation::VideoRotation0,
            timestamp_us: 2,
            buffer: I420Buffer::new_black(32, 24),
            frame_metadata: None,
        };
        source.capture_frame(&f2);
        source.clear_processor();

        assert_eq!(*inits.lock(), vec![(16, 16), (32, 24)]);
        assert_eq!(destroyed.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn nv12_processor_runs_without_i420_conversion() {
        use crate::video_frame::{NV12Buffer, VideoBuffer};

        struct Nv12Proc {
            nv12_calls: Arc<AtomicUsize>,
            i420_calls: Arc<AtomicUsize>,
        }
        impl VideoTrackProcessor for Nv12Proc {
            fn supports_nv12(&self) -> bool {
                true
            }
            fn process_nv12(
                &mut self,
                frame: VideoFrame<&NV12Buffer>,
            ) -> Result<Option<VideoFrame<NV12Buffer>>, String> {
                self.nv12_calls.fetch_add(1, Ordering::Relaxed);
                let out = NV12Buffer::new(frame.buffer.width(), frame.buffer.height());
                Ok(Some(VideoFrame {
                    rotation: frame.rotation,
                    timestamp_us: frame.timestamp_us,
                    frame_metadata: frame.frame_metadata,
                    buffer: out,
                }))
            }
            fn process(
                &mut self,
                frame: VideoFrame<I420Buffer>,
            ) -> Result<VideoFrame<I420Buffer>, String> {
                self.i420_calls.fetch_add(1, Ordering::Relaxed);
                Ok(frame)
            }
        }

        let nv12_calls = Arc::new(AtomicUsize::new(0));
        let i420_calls = Arc::new(AtomicUsize::new(0));
        let source =
            NativeVideoSource::new_inner(VideoResolution { width: 16, height: 16 }, false, false);
        source.set_processor(Some(Box::new(Nv12Proc {
            nv12_calls: nv12_calls.clone(),
            i420_calls: i420_calls.clone(),
        })));

        let f = VideoFrame {
            rotation: VideoRotation::VideoRotation0,
            timestamp_us: 1,
            buffer: NV12Buffer::new(16, 16),
            frame_metadata: None,
        };
        source.capture_frame(&f);
        source.clear_processor();

        assert_eq!(nv12_calls.load(Ordering::Relaxed), 1);
        assert_eq!(i420_calls.load(Ordering::Relaxed), 0);
    }

    fn frame(width: u32, height: u32) -> VideoFrame<I420Buffer> {
        VideoFrame {
            rotation: VideoRotation::VideoRotation0,
            timestamp_us: 1,
            buffer: I420Buffer::new_black(width, height),
            frame_metadata: None,
        }
    }

    #[tokio::test]
    async fn video_processor_can_replace_and_remove_itself() {
        use parking_lot::Mutex;

        struct Proc {
            name: &'static str,
            log: Arc<Mutex<Vec<String>>>,
            source: Weak<NativeVideoSource>,
        }
        impl VideoTrackProcessor for Proc {
            fn init(&mut self, _width: u32, _height: u32) -> Result<(), String> {
                self.log.lock().push(format!("{} init", self.name));
                if self.name == "third" {
                    self.source.upgrade().unwrap().clear_processor();
                }
                Ok(())
            }
            fn process(
                &mut self,
                frame: VideoFrame<I420Buffer>,
            ) -> Result<VideoFrame<I420Buffer>, String> {
                self.log.lock().push(format!("{} process", self.name));
                let next = if self.name == "first" { "second" } else { "third" };
                self.source.upgrade().unwrap().set_processor(Some(Box::new(Proc {
                    name: next,
                    log: self.log.clone(),
                    source: self.source.clone(),
                })));
                Ok(frame)
            }
            fn destroy(&mut self) {
                self.log.lock().push(format!("{} destroy", self.name));
            }
        }

        let log = Arc::new(Mutex::new(Vec::new()));
        let source = Arc::new(NativeVideoSource::new_inner(
            VideoResolution { width: 16, height: 16 },
            false,
            false,
        ));
        source.set_processor(Some(Box::new(Proc {
            name: "first",
            log: log.clone(),
            source: Arc::downgrade(&source),
        })));
        for _ in 0..4 {
            source.capture_frame(&frame(16, 16));
        }

        assert_eq!(
            *log.lock(),
            [
                "first init",
                "first process",
                "first destroy",
                "second init",
                "second process",
                "second destroy",
                "third init",
                "third destroy",
            ]
        );
    }

    #[tokio::test]
    async fn failed_resize_forces_a_new_init() {
        struct Proc {
            ready: bool,
            inits: Arc<AtomicUsize>,
            processed: Arc<AtomicUsize>,
        }
        impl VideoTrackProcessor for Proc {
            fn init(&mut self, width: u32, _height: u32) -> Result<(), String> {
                self.inits.fetch_add(1, Ordering::Relaxed);
                self.ready = width == 16;
                self.ready.then_some(()).ok_or_else(|| "unsupported size".to_owned())
            }
            fn process(
                &mut self,
                frame: VideoFrame<I420Buffer>,
            ) -> Result<VideoFrame<I420Buffer>, String> {
                assert!(self.ready, "processed without a successful init");
                self.processed.fetch_add(1, Ordering::Relaxed);
                Ok(frame)
            }
        }

        let inits = Arc::new(AtomicUsize::new(0));
        let processed = Arc::new(AtomicUsize::new(0));
        let source =
            NativeVideoSource::new_inner(VideoResolution { width: 16, height: 16 }, false, false);
        source.set_processor(Some(Box::new(Proc {
            ready: false,
            inits: inits.clone(),
            processed: processed.clone(),
        })));
        source.capture_frame(&frame(16, 16));
        source.capture_frame(&frame(32, 24));
        source.capture_frame(&frame(16, 16));

        assert_eq!(inits.load(Ordering::Relaxed), 3);
        assert_eq!(processed.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn failed_conversion_forwards_the_original_frame() {
        use crate::imp::video_frame::NativeBuffer;

        struct Proc {
            nv12: bool,
        }
        impl VideoTrackProcessor for Proc {
            fn supports_nv12(&self) -> bool {
                self.nv12
            }
            fn process(
                &mut self,
                _frame: VideoFrame<I420Buffer>,
            ) -> Result<VideoFrame<I420Buffer>, String> {
                panic!("there is no converted frame to process");
            }
        }

        let source =
            NativeVideoSource::new_inner(VideoResolution { width: 16, height: 16 }, false, false);
        for nv12 in [false, true] {
            source.set_processor(Some(Box::new(Proc { nv12 })));
            source.capture_frame(&VideoFrame {
                rotation: VideoRotation::VideoRotation0,
                timestamp_us: 1,
                buffer: NativeBuffer::unconvertible(16, 16),
                frame_metadata: None,
            });
        }
        // Counted when a frame goes on to WebRTC. The return value of `capture_frame` is no help
        // here: without a sink, WebRTC wants no frames.
        assert_eq!(source.captured_frames.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn dropping_the_last_source_destroys_its_processor() {
        struct Proc(Arc<AtomicUsize>);
        impl VideoTrackProcessor for Proc {
            fn process(
                &mut self,
                frame: VideoFrame<I420Buffer>,
            ) -> Result<VideoFrame<I420Buffer>, String> {
                Ok(frame)
            }
            fn destroy(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let destroyed = Arc::new(AtomicUsize::new(0));
        let source =
            NativeVideoSource::new_inner(VideoResolution { width: 16, height: 16 }, false, false);
        source.set_processor(Some(Box::new(Proc(destroyed.clone()))));
        let clone = source.clone();
        drop(source);
        assert_eq!(destroyed.load(Ordering::Relaxed), 0);
        drop(clone);
        assert_eq!(destroyed.load(Ordering::Relaxed), 1);
    }
}
