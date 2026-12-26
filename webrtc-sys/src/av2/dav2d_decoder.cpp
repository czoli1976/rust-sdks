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

#include <algorithm>
#include <cstring>
#include <memory>
#include <optional>

#include "api/video/i420_buffer.h"
#include "api/video/video_frame.h"
#include "av2/av2_codec.h"
#include "av2/av2_cpu.h"
#include "common_video/include/video_frame_buffer_pool.h"
#include "dav2d/dav2d.h"
#include "modules/video_coding/include/video_error_codes.h"
#include "rtc_base/logging.h"
#include "third_party/libyuv/include/libyuv/planar_functions.h"

namespace livekit_ffi {
namespace {

class Dav2dDecoder final : public webrtc::VideoDecoder {
 public:
  ~Dav2dDecoder() override { Release(); }

  bool Configure(const Settings& settings) override {
    Release();
    Dav2dSettings options;
    dav2d_default_settings(&options);
    options.n_threads = std::clamp(settings.number_of_cores(), 1, 4);
    options.max_frame_delay = 1;  // each frame comes out at once
    options.all_layers = 0;
    av2_decoder_cpu.BeforeStart();
    const int error = dav2d_open(&decoder_, &options);
    av2_decoder_cpu.AfterStart();
    if (error != 0) {
      decoder_ = nullptr;
      return false;
    }
    return true;
  }

  int32_t RegisterDecodeCompleteCallback(
      webrtc::DecodedImageCallback* callback) override {
    callback_ = callback;
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Release() override {
    if (decoder_) {
      av2_decoder_cpu.BeforeStop();
      dav2d_close(&decoder_);
    }
    buffer_pool_.Release();
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Decode(const webrtc::EncodedImage& image,
                 int64_t /*render_time_ms*/) override {
    if (!decoder_ || !callback_) {
      return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
    }
    const Av2CpuMeter::Call cpu(&av2_decoder_cpu);
    Dav2dData data = {};
    uint8_t* bytes = dav2d_data_create(&data, image.size());
    if (!bytes) {
      return WEBRTC_VIDEO_CODEC_MEMORY;
    }
    std::memcpy(bytes, image.data(), image.size());

    std::optional<uint8_t> qp;
    if (image.qp_ >= 0) {
      qp = static_cast<uint8_t>(std::min(image.qp_, 255));
    }
    int shown = 0;
    while (data.sz > 0) {
      int error = dav2d_send_data(decoder_, &data);
      if (error < 0 && error != DAV2D_ERR(EAGAIN)) {
        return Fail(&data, error);
      }
      Dav2dPicture picture = {};
      error = dav2d_get_picture(decoder_, &picture);
      if (error == DAV2D_ERR(EAGAIN)) {
        continue;
      }
      if (error < 0) {
        return Fail(&data, error);
      }
      const bool delivered = Deliver(picture, image, qp);
      dav2d_picture_unref(&picture);
      if (!delivered) {
        return Fail(&data, 0);
      }
      shown++;
    }
    return shown ? WEBRTC_VIDEO_CODEC_OK : WEBRTC_VIDEO_CODEC_NO_OUTPUT;
  }

  DecoderInfo GetDecoderInfo() const override {
    DecoderInfo info;
    info.implementation_name = "dav2d";
    info.is_hardware_accelerated = false;
    return info;
  }

 private:
  // WebRTC asks for a key frame after an error
  int32_t Fail(Dav2dData* data, int error) {
    RTC_LOG(LS_WARNING) << "dav2d could not decode a frame: " << error;
    if (data->sz > 0) {
      dav2d_data_unref(data);
    }
    dav2d_flush(decoder_);
    return WEBRTC_VIDEO_CODEC_ERROR;
  }

  bool Deliver(const Dav2dPicture& picture,
               const webrtc::EncodedImage& image,
               std::optional<uint8_t> qp) {
    if (picture.p.layout != DAV2D_PIXEL_LAYOUT_I420 || picture.p.bpc != 8) {
      RTC_LOG(LS_ERROR) << "Only 8-bit 4:2:0 AV2 is supported";
      return false;
    }
    webrtc::scoped_refptr<webrtc::I420Buffer> buffer =
        buffer_pool_.CreateI420Buffer(picture.p.w, picture.p.h);
    if (!buffer) {
      return false;
    }
    const int chroma_width = (picture.p.w + 1) / 2;
    const int chroma_height = (picture.p.h + 1) / 2;
    libyuv::CopyPlane(static_cast<const uint8_t*>(picture.data[0]),
                      static_cast<int>(picture.stride[0]),
                      buffer->MutableDataY(), buffer->StrideY(), picture.p.w,
                      picture.p.h);
    libyuv::CopyPlane(static_cast<const uint8_t*>(picture.data[1]),
                      static_cast<int>(picture.stride[1]),
                      buffer->MutableDataU(), buffer->StrideU(), chroma_width,
                      chroma_height);
    libyuv::CopyPlane(static_cast<const uint8_t*>(picture.data[2]),
                      static_cast<int>(picture.stride[1]),
                      buffer->MutableDataV(), buffer->StrideV(), chroma_width,
                      chroma_height);
    webrtc::VideoFrame::Builder builder;
    builder.set_video_frame_buffer(buffer).set_rtp_timestamp(
        image.RtpTimestamp());
    if (image.ColorSpace()) {
      builder.set_color_space(*image.ColorSpace());
    }
    webrtc::VideoFrame frame = builder.build();
    callback_->Decoded(frame, std::nullopt, qp);
    return true;
  }

  Dav2dContext* decoder_ = nullptr;
  webrtc::DecodedImageCallback* callback_ = nullptr;
  webrtc::VideoFrameBufferPool buffer_pool_{/*zero_initialize=*/false,
                                            /*max_number_of_buffers=*/150};
};

}  // namespace

std::unique_ptr<webrtc::VideoDecoder> CreateAv2Decoder() {
  return std::make_unique<Dav2dDecoder>();
}

}  // namespace livekit_ffi
