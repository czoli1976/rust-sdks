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

//! End-to-end loopback test verifying that `SvtAv2Encoder` encodes both
//! `NV12Buffer` and `I420Buffer` frames (mixed on the same track) and that
//! `dav2d` decodes them with accurate luma and chroma planes.

#![cfg(not(target_arch = "wasm32"))]

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use libwebrtc::{
    media_stream_track::MediaStreamTrack,
    peer_connection::*,
    peer_connection_factory::{native::PeerConnectionFactoryExt, *},
    prelude::*,
    rtp_transceiver::RtpTransceiverInit,
    stats::RtcStats,
    video_source::native::NativeVideoSource,
    video_stream::native::NativeVideoStream,
    MediaType,
};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;

const WIDTH: u32 = 320;
const HEIGHT: u32 = 180;

/// Deterministic 8-bit 4:2:0 color bars + gradient with distinct U and V values
/// so any U/V swap or stride corruption immediately shows up in chroma PSNR.
fn make_reference_planes(width: u32, height: u32) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let (w, h) = (width as usize, height as usize);
    let (cw, ch) = (w / 2, h / 2);
    let mut y = vec![0u8; w * h];
    let mut u = vec![0u8; cw * ch];
    let mut v = vec![0u8; cw * ch];

    for row in 0..h {
        for col in 0..w {
            y[row * w + col] = (32 + ((col * 180) / w) + ((row * 30) / h)) as u8;
        }
    }
    for row in 0..ch {
        for col in 0..cw {
            // Asymmetric U (left-to-right ramp) and V (top-to-bottom ramp)
            u[row * cw + col] = (64 + (col * 128) / cw) as u8;
            v[row * cw + col] = (192 - (row * 128) / ch) as u8;
        }
    }
    (y, u, v)
}

fn build_i420(width: u32, height: u32, y_ref: &[u8], u_ref: &[u8], v_ref: &[u8]) -> I420Buffer {
    let mut buf = I420Buffer::new(width, height);
    let (sy, su, sv) = buf.strides();
    let (y, u, v) = buf.data_mut();
    let (w, h) = (width as usize, height as usize);
    let (cw, ch) = (w / 2, h / 2);

    for row in 0..h {
        y[row * sy as usize..row * sy as usize + w].copy_from_slice(&y_ref[row * w..(row + 1) * w]);
    }
    for row in 0..ch {
        u[row * su as usize..row * su as usize + cw]
            .copy_from_slice(&u_ref[row * cw..(row + 1) * cw]);
        v[row * sv as usize..row * sv as usize + cw]
            .copy_from_slice(&v_ref[row * cw..(row + 1) * cw]);
    }
    buf
}

fn build_nv12(width: u32, height: u32, y_ref: &[u8], u_ref: &[u8], v_ref: &[u8]) -> NV12Buffer {
    // Use an intentionally padded stride to exercise non-tight stride handling.
    let stride_y = width + 32;
    let stride_uv = width + 32;
    let mut buf = NV12Buffer::with_strides(width, height, stride_y, stride_uv);
    let (sy, suv) = buf.strides();
    let (y, uv) = buf.data_mut();
    let (w, h) = (width as usize, height as usize);
    let (cw, ch) = (w / 2, h / 2);

    for row in 0..h {
        y[row * sy as usize..row * sy as usize + w].copy_from_slice(&y_ref[row * w..(row + 1) * w]);
    }
    for row in 0..ch {
        let dst_row = &mut uv[row * suv as usize..row * suv as usize + cw * 2];
        for col in 0..cw {
            dst_row[2 * col] = u_ref[row * cw + col];
            dst_row[2 * col + 1] = v_ref[row * cw + col];
        }
    }
    buf
}

fn plane_psnr(actual: &[u8], stride: usize, expected: &[u8], width: usize, height: usize) -> f64 {
    let mut sse = 0u64;
    for row in 0..height {
        let a = &actual[row * stride..row * stride + width];
        let e = &expected[row * width..(row + 1) * width];
        for (&x, &y) in a.iter().zip(e.iter()) {
            let d = x.abs_diff(y) as u64;
            sse += d * d;
        }
    }
    let count = (width * height) as f64;
    10.0 * (255.0 * 255.0 * count / (sse as f64).max(1.0)).log10()
}

#[tokio::test]
async fn av2_encodes_mixed_nv12_and_i420_frames() {
    let _ = env_logger::try_init();
    let factory = PeerConnectionFactory::default();
    let av2_codecs: Vec<_> = factory
        .get_rtp_sender_capabilities(MediaType::Video)
        .codecs
        .into_iter()
        .filter(|c| {
            c.mime_type.eq_ignore_ascii_case("video/AV2X")
                || c.mime_type.eq_ignore_ascii_case("video/rtx")
        })
        .collect();
    if !av2_codecs.iter().any(|c| c.mime_type.eq_ignore_ascii_case("video/AV2X")) {
        // AV2 is optional and built only when LK_AV2_DIR is set.
        return;
    }

    let config = RtcConfiguration::default();
    let sender_pc = factory.create_peer_connection(config.clone()).unwrap();
    let receiver_pc = factory.create_peer_connection(config).unwrap();

    let (to_receiver, mut for_receiver) = mpsc::unbounded_channel();
    let (to_sender, mut for_sender) = mpsc::unbounded_channel();
    sender_pc.on_ice_candidate(Some(Box::new(move |c| drop(to_receiver.send(c)))));
    receiver_pc.on_ice_candidate(Some(Box::new(move |c| drop(to_sender.send(c)))));

    let (track_tx, mut track_rx) = mpsc::unbounded_channel();
    receiver_pc.on_track(Some(Box::new(move |event| drop(track_tx.send(event.track)))));

    let source = NativeVideoSource::new(VideoResolution { width: WIDTH, height: HEIGHT }, false);
    let track = factory.create_video_track("av2-nv12", source.clone());
    let transceiver = sender_pc
        .add_transceiver(
            MediaStreamTrack::Video(track),
            RtpTransceiverInit {
                direction: RtpTransceiverDirection::SendOnly,
                stream_ids: vec!["av2-nv12".into()],
                send_encodings: vec![RtpEncodingParameters {
                    max_bitrate: Some(800_000),
                    max_framerate: Some(30.0),
                    ..Default::default()
                }],
            },
        )
        .unwrap();
    transceiver.set_codec_preferences(av2_codecs).unwrap();

    let offer = sender_pc.create_offer(OfferOptions::default()).await.unwrap();
    sender_pc.set_local_description(offer.clone()).await.unwrap();
    receiver_pc.set_remote_description(offer).await.unwrap();
    let answer = receiver_pc.create_answer(AnswerOptions::default()).await.unwrap();
    receiver_pc.set_local_description(answer.clone()).await.unwrap();
    sender_pc.set_remote_description(answer).await.unwrap();

    let (sender_ice, receiver_ice) = (sender_pc.clone(), receiver_pc.clone());
    let ice_a = tokio::spawn(async move {
        while let Some(c) = for_receiver.recv().await {
            let _ = receiver_ice.add_ice_candidate(c).await;
        }
    });
    let ice_b = tokio::spawn(async move {
        while let Some(c) = for_sender.recv().await {
            let _ = sender_ice.add_ice_candidate(c).await;
        }
    });

    let (y_ref, u_ref, v_ref) = make_reference_planes(WIDTH, HEIGHT);
    let nv12_buf = build_nv12(WIDTH, HEIGHT, &y_ref, &u_ref, &v_ref);
    let (mut i420_y_ref, mut i420_u_ref, mut i420_v_ref) = make_reference_planes(WIDTH, HEIGHT);
    for plane in [&mut i420_y_ref, &mut i420_u_ref, &mut i420_v_ref] {
        for sample in plane.iter_mut() {
            *sample = 255 - *sample;
        }
    }
    let i420_buf = build_i420(WIDTH, HEIGHT, &i420_y_ref, &i420_u_ref, &i420_v_ref);

    // Phase 1 sends NV12 frames exclusively so good I420 frames cannot mask
    // NV12 stride or U/V corruption; Phase 2 interleaves NV12 and I420 on the
    // same encoder instance to exercise per-frame layout switching.
    let mixed_phase = Arc::new(AtomicBool::new(false));
    let feeder_mixed = mixed_phase.clone();

    let feeder = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(33));
        let start = Instant::now();
        for i in 0u64.. {
            tick.tick().await;
            let ts = start.elapsed().as_micros() as i64;
            if feeder_mixed.load(Ordering::Acquire) && i % 2 == 1 {
                let mut frame = VideoFrame::new(VideoRotation::VideoRotation0, &i420_buf);
                frame.timestamp_us = ts;
                source.capture_frame(&frame);
            } else {
                let mut frame = VideoFrame::new(VideoRotation::VideoRotation0, &nv12_buf);
                frame.timestamp_us = ts;
                source.capture_frame(&frame);
            }
        }
    });

    let track = tokio::time::timeout(Duration::from_secs(10), track_rx.recv())
        .await
        .expect("no remote track arrived")
        .unwrap();
    let MediaStreamTrack::Video(video_track) = track else {
        panic!("expected video track");
    };
    let mut stream = NativeVideoStream::new(video_track);

    const WARMUP_FRAMES: usize = 2;
    const NV12_CHECKED_FRAMES: usize = 10;
    const MIXED_NV12_CHECKED_FRAMES: usize = 12;
    const MIXED_I420_CHECKED_FRAMES: usize = 12;

    let mut nv12_decoded = 0usize;
    let mut nv12_checked = 0usize;
    let mut nv12_min_y = f64::INFINITY;
    let mut nv12_min_u = f64::INFINITY;
    let mut nv12_min_v = f64::INFINITY;

    let mut mixed_nv12_checked = 0usize;
    let mut mixed_nv12_min_y = f64::INFINITY;
    let mut mixed_nv12_min_u = f64::INFINITY;
    let mut mixed_nv12_min_v = f64::INFINITY;

    let mut mixed_i420_checked = 0usize;
    let mut mixed_i420_min_y = f64::INFINITY;
    let mut mixed_i420_min_u = f64::INFINITY;
    let mut mixed_i420_min_v = f64::INFINITY;
    let mut mixed_unmatched_checked = 0usize;

    let deadline = Instant::now() + Duration::from_secs(15);

    while (mixed_nv12_checked < MIXED_NV12_CHECKED_FRAMES
        || mixed_i420_checked < MIXED_I420_CHECKED_FRAMES)
        && Instant::now() < deadline
    {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Ok(Some(frame)) = tokio::time::timeout(remaining, stream.next()).await else {
            break;
        };
        let i420 = frame.buffer.to_i420();
        if i420.width() != WIDTH || i420.height() != HEIGHT {
            continue;
        }
        let (sy, su, sv) = i420.strides();
        let (dy, du, dv) = i420.data();
        let (w, h) = (WIDTH as usize, HEIGHT as usize);
        let y_psnr = plane_psnr(dy, sy as usize, &y_ref, w, h);
        let u_psnr = plane_psnr(du, su as usize, &u_ref, w / 2, h / 2);
        let v_psnr = plane_psnr(dv, sv as usize, &v_ref, w / 2, h / 2);

        if nv12_checked < NV12_CHECKED_FRAMES {
            nv12_decoded += 1;
            if nv12_decoded > WARMUP_FRAMES {
                nv12_min_y = nv12_min_y.min(y_psnr);
                nv12_min_u = nv12_min_u.min(u_psnr);
                nv12_min_v = nv12_min_v.min(v_psnr);
                nv12_checked += 1;
                if nv12_checked == NV12_CHECKED_FRAMES {
                    mixed_phase.store(true, Ordering::Release);
                }
            }
        } else {
            let i420_y_psnr = plane_psnr(dy, sy as usize, &i420_y_ref, w, h);
            let i420_u_psnr = plane_psnr(du, su as usize, &i420_u_ref, w / 2, h / 2);
            let i420_v_psnr = plane_psnr(dv, sv as usize, &i420_v_ref, w / 2, h / 2);

            let nv12_score = y_psnr + u_psnr + v_psnr;
            let i420_score = i420_y_psnr + i420_u_psnr + i420_v_psnr;

            let nv12_matches = y_psnr >= 30.0 && u_psnr >= 30.0 && v_psnr >= 30.0;
            let i420_matches =
                i420_y_psnr >= 30.0 && i420_u_psnr >= 30.0 && i420_v_psnr >= 30.0;

            if nv12_matches && (!i420_matches || nv12_score > i420_score) {
                mixed_nv12_min_y = mixed_nv12_min_y.min(y_psnr);
                mixed_nv12_min_u = mixed_nv12_min_u.min(u_psnr);
                mixed_nv12_min_v = mixed_nv12_min_v.min(v_psnr);
                mixed_nv12_checked += 1;
            } else if i420_matches {
                mixed_i420_min_y = mixed_i420_min_y.min(i420_y_psnr);
                mixed_i420_min_u = mixed_i420_min_u.min(i420_u_psnr);
                mixed_i420_min_v = mixed_i420_min_v.min(i420_v_psnr);
                mixed_i420_checked += 1;
            } else {
                mixed_unmatched_checked += 1;
            }
        }
    }

    let mut encoder_impl = String::new();
    let mut frames_encoded = 0u32;
    for stat in transceiver.sender().get_stats().await.unwrap() {
        if let RtcStats::OutboundRtp(s) = stat {
            encoder_impl = s.outbound.encoder_implementation;
            frames_encoded = s.outbound.frames_encoded;
        }
    }

    feeder.abort();
    ice_a.abort();
    ice_b.abort();
    sender_pc.close();
    receiver_pc.close();

    assert_eq!(
        mixed_unmatched_checked, 0,
        "expected every mixed-phase frame to match a reference at >=30 dB on each plane, got {mixed_unmatched_checked} unmatched frames"
    );
    assert_eq!(
        nv12_checked, NV12_CHECKED_FRAMES,
        "expected {NV12_CHECKED_FRAMES} NV12-only decoded frames after warm-up, got {nv12_checked} (encoded {frames_encoded} via {encoder_impl})"
    );
    assert_eq!(
        mixed_nv12_checked, MIXED_NV12_CHECKED_FRAMES,
        "expected {MIXED_NV12_CHECKED_FRAMES} NV12-matching decoded frames in the mixed phase, got {mixed_nv12_checked} (encoded {frames_encoded} via {encoder_impl})"
    );
    assert_eq!(
        mixed_i420_checked, MIXED_I420_CHECKED_FRAMES,
        "expected {MIXED_I420_CHECKED_FRAMES} I420-matching decoded frames in the mixed phase, got {mixed_i420_checked} (encoded {frames_encoded} via {encoder_impl})"
    );
    assert_eq!(encoder_impl, "SVT-AV2", "expected SVT-AV2 encoder");
    println!(
        "AV2 NV12 loopback ({frames_encoded} encoded via {encoder_impl}): NV12-only min PSNR Y={nv12_min_y:.2} dB U={nv12_min_u:.2} dB V={nv12_min_v:.2} dB; mixed-phase NV12 min PSNR Y={mixed_nv12_min_y:.2} dB U={mixed_nv12_min_u:.2} dB V={mixed_nv12_min_v:.2} dB; mixed-phase I420 min PSNR Y={mixed_i420_min_y:.2} dB U={mixed_i420_min_u:.2} dB V={mixed_i420_min_v:.2} dB"
    );
    assert!(nv12_min_y >= 30.0, "NV12-only min luma PSNR too low: {nv12_min_y:.2} dB");
    assert!(nv12_min_u >= 30.0, "NV12-only min Cb/U PSNR too low: {nv12_min_u:.2} dB");
    assert!(nv12_min_v >= 30.0, "NV12-only min Cr/V PSNR too low: {nv12_min_v:.2} dB");
    assert!(
        mixed_nv12_min_y >= 30.0,
        "mixed-phase NV12 min luma PSNR too low: {mixed_nv12_min_y:.2} dB"
    );
    assert!(
        mixed_nv12_min_u >= 30.0,
        "mixed-phase NV12 min Cb/U PSNR too low: {mixed_nv12_min_u:.2} dB"
    );
    assert!(
        mixed_nv12_min_v >= 30.0,
        "mixed-phase NV12 min Cr/V PSNR too low: {mixed_nv12_min_v:.2} dB"
    );
    assert!(
        mixed_i420_min_y >= 30.0,
        "mixed-phase I420 min luma PSNR too low: {mixed_i420_min_y:.2} dB"
    );
    assert!(
        mixed_i420_min_u >= 30.0,
        "mixed-phase I420 min Cb/U PSNR too low: {mixed_i420_min_u:.2} dB"
    );
    assert!(
        mixed_i420_min_v >= 30.0,
        "mixed-phase I420 min Cr/V PSNR too low: {mixed_i420_min_v:.2} dB"
    );
}
