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

#include <chrono>
#include <condition_variable>
#include <cstdio>
#include <cstring>
#include <mutex>

#if defined(__APPLE__)
#include <mach/mach.h>
#endif
#if defined(__linux__) || defined(__APPLE__)
#include <dirent.h>
#endif

#include "../src/av2/svt_av2_encoder.cpp"

namespace {

int CountDirEntries(const char* path) {
  DIR* dir = opendir(path);
  if (!dir)
    return -1;
  int count = 0;
  while (dirent* entry = readdir(dir)) {
    if (entry->d_name[0] == '.')
      continue;
    ++count;
  }
  closedir(dir);
  return count;
}

int ThreadCount() {
#if defined(__linux__)
  return CountDirEntries("/proc/self/task");
#elif defined(__APPLE__)
  thread_act_array_t threads = nullptr;
  mach_msg_type_number_t count = 0;
  if (task_threads(mach_task_self(), &threads, &count) != KERN_SUCCESS)
    return -1;
  for (mach_msg_type_number_t i = 0; i < count; ++i)
    mach_port_deallocate(mach_task_self(), threads[i]);
  vm_deallocate(mach_task_self(), reinterpret_cast<vm_address_t>(threads),
                count * sizeof(thread_t));
  return static_cast<int>(count);
#else
  return -1;
#endif
}

int FdCount() {
#if defined(__linux__)
  return CountDirEntries("/proc/self/fd");
#elif defined(__APPLE__)
  return CountDirEntries("/dev/fd");
#else
  return -1;
#endif
}

// Runtime bookkeeping can leave a couple of extra threads or FDs; a leaked
// encoder receiver or SVT pool grows well past that.
bool ResourcesNearBaseline(int baseline_threads, int baseline_fds) {
  const int threads = ThreadCount();
  const int fds = FdCount();
  return threads >= 0 && fds >= 0 && threads <= baseline_threads + 2 &&
         fds <= baseline_fds + 8;
}

}  // namespace

// Exercise the actual adapter, including receiver-thread callbacks and reuse.
class Sink final : public webrtc::EncodedImageCallback {
 public:
  Result OnEncodedImage(const webrtc::EncodedImage&,
                        const webrtc::CodecSpecificInfo*) override {
    std::lock_guard<std::mutex> lock(mutex);
    Result result(Result::OK);
    result.drop_next_frame = encoded++ == 0;
    changed.notify_all();
    return result;
  }
  void OnFrameDropped(uint32_t timestamp, int spatial, bool end) override {
    std::lock_guard<std::mutex> lock(mutex);
    if (spatial != 0 || !end)
      std::abort();
    last_dropped_timestamp = timestamp;
    ++dropped;
    changed.notify_all();
  }
  bool Wait(int count) {
    std::unique_lock<std::mutex> lock(mutex);
    return changed.wait_for(lock, std::chrono::seconds(3),
                            [&] { return encoded >= count; });
  }
  void Reset() {
    std::lock_guard<std::mutex> lock(mutex);
    encoded = dropped = 0;
    last_dropped_timestamp = 0;
  }
  std::mutex mutex;
  std::condition_variable changed;
  int encoded = 0, dropped = 0;
  uint32_t last_dropped_timestamp = 0;
};

int main() {
  Sink sink;
  livekit_ffi::SvtAv2Encoder encoder;
  if (encoder.GetEncoderInfo().has_trusted_rate_controller)
    return 1;
  webrtc::VideoCodec codec = {};
  codec.codecType = webrtc::kVideoCodecGeneric;
  codec.width = 1280;
  codec.height = 720;
  codec.maxFramerate = 30;
  codec.startBitrate = 1000;
  webrtc::VideoEncoder::Settings settings(
      webrtc::VideoEncoder::Capabilities(false), 4, 1200);
  auto buffer = webrtc::I420Buffer::Create(1280, 720);
  std::memset(buffer->MutableDataY(), 80, 1280 * 720);
  std::memset(buffer->MutableDataU(), 128, 640 * 360);
  std::memset(buffer->MutableDataV(), 128, 640 * 360);
  encoder.RegisterEncodeCompleteCallback(&sink);
  auto probe = webrtc::VideoFrame::Builder()
                   .set_video_frame_buffer(buffer)
                   .set_rtp_timestamp(1)
                   .build();
  int baseline_threads = ThreadCount();
  int baseline_fds = FdCount();
  if (baseline_threads < 0 || baseline_fds < 0)
    return 11;

  // Initialization failure: invalid parameters never start native resources.
  webrtc::VideoCodec invalid = codec;
  invalid.width = 0;
  if (encoder.InitEncode(&invalid, settings) != WEBRTC_VIDEO_CODEC_ERR_PARAMETER)
    return 12;
  encoder.Release();
  if (!ResourcesNearBaseline(baseline_threads, baseline_fds) ||
      encoder.Encode(probe, nullptr) != WEBRTC_VIDEO_CODEC_UNINITIALIZED)
    return 13;

  // Partial initialization: 1x1 passes the adapter checks. If SVT rejects it
  // after a handle exists, cleanup must still leave the adapter reusable.
  webrtc::VideoCodec partial = codec;
  partial.width = 1;
  partial.height = 1;
  if (encoder.InitEncode(&partial, settings) == WEBRTC_VIDEO_CODEC_OK)
    return 14;  // partial-init path was not exercised
  encoder.Release();
  if (!ResourcesNearBaseline(baseline_threads, baseline_fds) ||
      encoder.Encode(probe, nullptr) != WEBRTC_VIDEO_CODEC_UNINITIALIZED)
    return 15;
  if (encoder.InitEncode(&codec, settings) != WEBRTC_VIDEO_CODEC_OK)
    return 16;
  encoder.Release();
  if (!ResourcesNearBaseline(baseline_threads, baseline_fds) ||
      encoder.Encode(probe, nullptr) != WEBRTC_VIDEO_CODEC_UNINITIALIZED)
    return 17;
  // First successful init can start process-wide runtime threads; later
  // Release checks compare against that warmed baseline.
  baseline_threads = ThreadCount();
  baseline_fds = FdCount();
  if (baseline_threads < 0 || baseline_fds < 0)
    return 11;

  for (int cycle = 0; cycle < 3; ++cycle) {
    sink.Reset();
    if (encoder.InitEncode(&codec, settings) != WEBRTC_VIDEO_CODEC_OK)
      return 2;
    for (int n = 0; n < 12; ++n) {
      auto frame = webrtc::VideoFrame::Builder()
                       .set_video_frame_buffer(buffer)
                       .set_timestamp_ms(n * 33)
                       .set_rtp_timestamp(90000 + n * 3000)
                       .build();
      int result = encoder.Encode(frame, nullptr);
      if (n == 1) {
        if (result != WEBRTC_VIDEO_CODEC_NO_OUTPUT || sink.dropped != 1 ||
            sink.last_dropped_timestamp != 90000 + 1 * 3000)
          return 3;
      } else {
        if (result != WEBRTC_VIDEO_CODEC_OK || !sink.Wait(n == 0 ? 1 : n))
          return 4;
        encoder.RegisterEncodeCompleteCallback(
            &sink);  // synchronize callback completion
      }
    }
    encoder.Release();
    if (sink.encoded != 11 || sink.dropped != 1)
      return 5;
    if (!ResourcesNearBaseline(baseline_threads, baseline_fds) ||
        encoder.Encode(probe, nullptr) != WEBRTC_VIDEO_CODEC_UNINITIALIZED)
      return 18;
  }
  // A zero allocation pauses without submitting a reference; resume is live.
  sink.Reset();
  if (encoder.InitEncode(&codec, settings) != WEBRTC_VIDEO_CODEC_OK)
    return 8;
  auto paused_frame = webrtc::VideoFrame::Builder()
                          .set_video_frame_buffer(buffer)
                          .set_rtp_timestamp(321)
                          .build();
  webrtc::VideoBitrateAllocation allocation;
  encoder.SetRates(webrtc::VideoEncoder::RateControlParameters(allocation, 30));
  if (encoder.Encode(paused_frame, nullptr) != WEBRTC_VIDEO_CODEC_NO_OUTPUT ||
      sink.dropped != 1)
    return 9;
  allocation.SetBitrate(0, 0, 1000000);
  encoder.SetRates(webrtc::VideoEncoder::RateControlParameters(allocation, 30));
  paused_frame.set_rtp_timestamp(3321);
  if (encoder.Encode(paused_frame, nullptr) != WEBRTC_VIDEO_CODEC_OK ||
      !sink.Wait(1))
    return 10;
  encoder.Release();
  // Flush an in-flight input, then initialize the same adapter again. The
  // callback's final drop request must not leak into the next initialization.
  sink.Reset();
  if (encoder.InitEncode(&codec, settings) != WEBRTC_VIDEO_CODEC_OK)
    return 6;
  auto frame = webrtc::VideoFrame::Builder()
                   .set_video_frame_buffer(buffer)
                   .set_rtp_timestamp(123)
                   .build();
  if (encoder.Encode(frame, nullptr) != WEBRTC_VIDEO_CODEC_OK)
    return 19;
  encoder.Release();
  if (sink.encoded != 1)
    return 20;
  sink.Reset();
  if (encoder.InitEncode(&codec, settings) != WEBRTC_VIDEO_CODEC_OK ||
      encoder.Encode(frame, nullptr) != WEBRTC_VIDEO_CODEC_OK || !sink.Wait(1))
    return 7;
  encoder.Release();
  encoder.RegisterEncodeCompleteCallback(nullptr);
  std::puts(
      "PASS trusted=false; callback input drop; three reuse cycles; "
      "pause/resume; in-flight release and reinitialize");
}
