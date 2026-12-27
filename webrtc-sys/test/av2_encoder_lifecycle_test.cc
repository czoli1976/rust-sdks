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

#include <condition_variable>
#include <cstdio>
#include <cstring>
#include <mutex>

#include "../src/av2/svt_av2_encoder.cpp"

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
  void OnFrameDropped(uint32_t, int spatial, bool end) override {
    std::lock_guard<std::mutex> lock(mutex);
    if (spatial != 0 || !end)
      std::abort();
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
  }
  std::mutex mutex;
  std::condition_variable changed;
  int encoded = 0, dropped = 0;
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
        if (result != WEBRTC_VIDEO_CODEC_NO_OUTPUT || sink.dropped != 1)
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
  encoder.Encode(frame, nullptr);
  encoder.Release();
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
