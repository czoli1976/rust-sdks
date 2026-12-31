/*
 * Copyright 2026 LiveKit, Inc.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

#pragma once

#include <cstddef>
#include <cstdint>
#include <memory>

namespace webrtc {
class CustomProcessing;
}

namespace livekit_ffi {

using CapturePostProcessInitFn = void (*)(int32_t sample_rate_hz,
                                          int32_t num_channels);
using CapturePostProcessFn = void (*)(float* interleaved,
                                      size_t num_frames,
                                      int32_t sample_rate_hz,
                                      int32_t num_channels);

extern "C" {
void lk_set_capture_post_processor_callbacks(CapturePostProcessInitFn init_fn,
                                             CapturePostProcessFn process_fn);
void lk_clear_capture_post_processor_callbacks();
// Number of processors alive in the process, for lifecycle tests.
size_t lk_live_capture_post_processors();
}

std::unique_ptr<webrtc::CustomProcessing> create_capture_post_processor();

}  // namespace livekit_ffi
