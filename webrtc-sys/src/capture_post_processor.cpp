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

#include "livekit/capture_post_processor.h"

#include <algorithm>
#include <atomic>
#include <string>
#include <vector>

#include "api/audio/audio_processing.h"
#include "modules/audio_processing/audio_buffer.h"

namespace livekit_ffi {

namespace {

std::atomic<CapturePostProcessInitFn> g_init_fn{nullptr};
std::atomic<CapturePostProcessFn> g_process_fn{nullptr};
std::atomic<size_t> g_live_processors{0};

constexpr float kInt16Scale = 32768.0f;
constexpr float kInvInt16Scale = 1.0f / 32768.0f;

class CapturePostProcessorProxy final : public webrtc::CustomProcessing {
 public:
  CapturePostProcessorProxy() { ++g_live_processors; }
  ~CapturePostProcessorProxy() override { --g_live_processors; }

  void Initialize(int sample_rate_hz, int num_channels) override {
    sample_rate_hz_ = sample_rate_hz;
    num_channels_ = num_channels;
    if (auto init = g_init_fn.load(std::memory_order_acquire)) {
      init(static_cast<int32_t>(sample_rate_hz),
           static_cast<int32_t>(num_channels));
    }
  }

  void Process(webrtc::AudioBuffer* audio) override {
    auto process = g_process_fn.load(std::memory_order_acquire);
    if (!process || !audio) {
      return;
    }

    const size_t num_frames = audio->num_frames();
    const size_t num_channels = audio->num_channels();
    if (num_frames == 0 || num_channels == 0) {
      return;
    }

    const size_t total = num_frames * num_channels;
    if (interleaved_.size() != total) {
      interleaved_.resize(total);
    }

    // WebRTC's AudioBuffer stores float samples in [-32768.0, 32767.0].
    float* const* channels = audio->channels();
    for (size_t i = 0; i < num_frames; ++i) {
      const size_t base = i * num_channels;
      for (size_t c = 0; c < num_channels; ++c) {
        interleaved_[base + c] = channels[c][i] * kInvInt16Scale;
      }
    }

    process(interleaved_.data(), num_frames,
            static_cast<int32_t>(sample_rate_hz_),
            static_cast<int32_t>(num_channels));

    for (size_t i = 0; i < num_frames; ++i) {
      const size_t base = i * num_channels;
      for (size_t c = 0; c < num_channels; ++c) {
        const float scaled = interleaved_[base + c] * kInt16Scale;
        channels[c][i] = std::clamp(scaled, -32768.0f, 32767.0f);
      }
    }
  }

  std::string ToString() const override {
    return "LiveKitCapturePostProcessorProxy";
  }

  void SetRuntimeSetting(
      webrtc::AudioProcessing::RuntimeSetting /*setting*/) override {}

 private:
  int sample_rate_hz_ = 48000;
  int num_channels_ = 1;
  std::vector<float> interleaved_;
};

}  // namespace

extern "C" {

void lk_set_capture_post_processor_callbacks(CapturePostProcessInitFn init_fn,
                                             CapturePostProcessFn process_fn) {
  g_init_fn.store(init_fn, std::memory_order_release);
  g_process_fn.store(process_fn, std::memory_order_release);
}

void lk_clear_capture_post_processor_callbacks() {
  g_process_fn.store(nullptr, std::memory_order_release);
  g_init_fn.store(nullptr, std::memory_order_release);
}

size_t lk_live_capture_post_processors() {
  return g_live_processors.load();
}

}  // extern "C"

std::unique_ptr<webrtc::CustomProcessing> create_capture_post_processor() {
  return std::make_unique<CapturePostProcessorProxy>();
}

}  // namespace livekit_ffi
