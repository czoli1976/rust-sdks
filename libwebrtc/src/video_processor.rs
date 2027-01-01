// Copyright 2026 LiveKit, Inc.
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

use crate::video_frame::{I420Buffer, NV12Buffer, VideoFrame};

/// Custom frame processor invoked on captured local video frames before they
/// are passed to libwebrtc's encoder pipeline.
///
/// Implementations run synchronously on the capture thread. Return `Err(_)` to
/// log a warning and pass the original frame through so video never stalls.
pub trait VideoTrackProcessor: Send + Sync + 'static {
    /// Called once before the first frame and again whenever frame dimensions change.
    fn init(&mut self, _width: u32, _height: u32) -> Result<(), String> {
        Ok(())
    }

    /// Return `true` if this processor handles `NV12Buffer` inputs natively via
    /// [`VideoTrackProcessor::process_nv12`] without converting through I420.
    fn supports_nv12(&self) -> bool {
        false
    }

    /// Transform an NV12 frame natively. Return `Ok(None)` to pass the original
    /// frame through unmodified with zero copy.
    fn process_nv12(
        &mut self,
        _frame: VideoFrame<&NV12Buffer>,
    ) -> Result<Option<VideoFrame<NV12Buffer>>, String> {
        Err("NV12 processing not implemented".to_string())
    }

    /// Return `true` if this processor handles Apple `CVPixelBuffer`-backed
    /// `NativeBuffer` inputs directly on GPU/ANE without CPU readback or copy.
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    fn supports_cv_pixel_buffer(&self) -> bool {
        false
    }

    /// Transform a `CVPixelBuffer`-backed `NativeBuffer` natively. Return
    /// `Ok(None)` to pass the original frame through unmodified with zero copy.
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    fn process_cv_pixel_buffer(
        &mut self,
        _frame: VideoFrame<&crate::video_frame::native::NativeBuffer>,
    ) -> Result<Option<VideoFrame<crate::video_frame::native::NativeBuffer>>, String> {
        Err("CVPixelBuffer processing not implemented".to_string())
    }

    /// Transform an I420 frame and return the processed frame.
    fn process(&mut self, frame: VideoFrame<I420Buffer>) -> Result<VideoFrame<I420Buffer>, String>;

    /// Called when the processor is removed or replaced, or its source is dropped.
    fn destroy(&mut self) {}
}
