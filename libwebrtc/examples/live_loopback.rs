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

//! A call with live pictures between two peer connections in this process.
//! Reads 8-bit 4:2:0 frames from stdin, and writes each decoded frame to
//! stdout after its width and height (32 bits, little endian).
//!
//! cargo run -p libwebrtc --example live_loopback -- WIDTH HEIGHT [CODEC] [KBPS]

use std::{
    io::{Read, Write},
    time::{Duration, Instant},
};

use libwebrtc::{
    media_stream_track::MediaStreamTrack,
    peer_connection::*,
    peer_connection_factory::{native::PeerConnectionFactoryExt, *},
    prelude::*,
    rtp_transceiver::RtpTransceiverInit,
    stats::{InboundRtpStats, OutboundRtpStats, RtcStats},
    video_source::native::NativeVideoSource,
    video_stream::native::NativeVideoStream,
    MediaType,
};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;

fn copy_plane(to: &mut [u8], to_stride: usize, from: &[u8], from_stride: usize, width: usize) {
    for (to, from) in to.chunks_mut(to_stride).zip(from.chunks(from_stride)) {
        to[..width].copy_from_slice(&from[..width]);
    }
}

extern "C" {
    // webrtc-sys/src/av2/av2_cpu.cpp
    fn lk_av2_encoder_cpu_ns() -> u64;
    fn lk_av2_decoder_cpu_ns() -> u64;
}

// One line per second on stderr: "STATS", then "name=value" fields between tabs. Rates and times are those of the last
// second.
async fn print_stats(sender: PeerConnection, receiver: PeerConnection) {
    let mut last_out = OutboundRtpStats::default();
    let mut last_in = InboundRtpStats::default();
    let mut last_time = Instant::now();
    let mut last_cpu = [0u64; 2];
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let seconds = last_time.elapsed().as_secs_f64();
        last_time = Instant::now();
        let mut fields = Vec::new();
        let cpu = unsafe { [lk_av2_encoder_cpu_ns(), lk_av2_decoder_cpu_ns()] };
        for (n, name) in ["encoder_cpu", "decoder_cpu"].iter().enumerate() {
            let used = cpu[n].saturating_sub(last_cpu[n]) as f64 / 1e9;
            fields.push(format!("{name}={:.0}", used / seconds * 100.0));
        }
        last_cpu = cpu;
        for stat in sender.get_stats().await.unwrap_or_default() {
            match stat {
                RtcStats::OutboundRtp(s) => {
                    let (now, old) = (&s.outbound, &last_out.outbound);
                    let frames = (now.frames_encoded - old.frames_encoded) as f64;
                    let sent = (s.sent.bytes_sent - last_out.sent.bytes_sent) as f64;
                    fields.push(format!("encoder={}", now.encoder_implementation));
                    fields.push(format!("sent_size={}x{}", now.frame_width, now.frame_height));
                    fields.push(format!("sent_fps={:.0}", frames / seconds));
                    fields.push(format!("sent_kbps={:.0}", sent * 8.0 / 1000.0 / seconds));
                    fields.push(format!("target_kbps={:.0}", now.target_bitrate / 1000.0));
                    fields.push(format!(
                        "encode_ms={:.1}",
                        (now.total_encode_time - old.total_encode_time) * 1000.0 / frames.max(1.0)
                    ));
                    fields.push(format!(
                        "qp={:.0}",
                        now.qp_sum.saturating_sub(old.qp_sum) as f64 / frames.max(1.0)
                    ));
                    fields.push(format!("sent_keys={}", now.key_frames_encoded));
                    fields.push(format!("limited={:?}", now.quality_limitation_reason));
                    last_out = s;
                }
                RtcStats::CandidatePair(s) if s.candidate_pair.nominated => fields.push(format!(
                    "rtt_ms={:.1}",
                    s.candidate_pair.current_round_trip_time * 1000.0
                )),
                _ => {}
            }
        }
        for stat in receiver.get_stats().await.unwrap_or_default() {
            if let RtcStats::InboundRtp(s) = stat {
                let (now, old) = (&s.inbound, &last_in.inbound);
                let frames = now.frames_decoded.saturating_sub(old.frames_decoded) as f64;
                let emitted =
                    now.jitter_buffer_emitted_count.saturating_sub(old.jitter_buffer_emitted_count);
                let received = now.bytes_received.saturating_sub(old.bytes_received) as f64;
                fields.push(format!("decoder={}", now.decoder_implementation));
                fields.push(format!("got_size={}x{}", now.frame_width, now.frame_height));
                fields.push(format!("got_fps={:.0}", frames / seconds));
                fields.push(format!("got_kbps={:.0}", received * 8.0 / 1000.0 / seconds));
                fields.push(format!(
                    "decode_ms={:.1}",
                    (now.total_decode_time - old.total_decode_time) * 1000.0 / frames.max(1.0)
                ));
                fields.push(format!(
                    "buffer_ms={:.0}",
                    (now.jitter_buffer_delay - old.jitter_buffer_delay) * 1000.0
                        / (emitted as f64).max(1.0)
                ));
                for (name, now, old) in [
                    (
                        "buffer_target_ms",
                        now.jitter_buffer_target_delay,
                        old.jitter_buffer_target_delay,
                    ),
                    (
                        "buffer_minimum_ms",
                        now.jitter_buffer_minimum_delay,
                        old.jitter_buffer_minimum_delay,
                    ),
                    ("assembly_ms", now.total_assembly_time, old.total_assembly_time),
                    ("processing_ms", now.total_processing_delay, old.total_processing_delay),
                ] {
                    let ms = (now - old) * 1000.0 / (emitted as f64).max(1.0);
                    fields.push(format!("{name}={ms:.0}"));
                }
                fields.push(format!("got_keys={}", now.key_frames_decoded));
                fields.push(format!("dropped={}", now.frames_dropped));
                fields.push(format!("freezes={}", now.freeze_count));
                fields.push(format!("lost={}", s.received.packets_lost));
                last_in = s;
            }
        }
        eprintln!("STATS\t{}", fields.join("\t"));
    }
}

#[tokio::main]
async fn main() {
    env_logger::init();
    let args: Vec<String> = std::env::args().collect();
    let arg = |n: usize, fallback: &str| args.get(n).cloned().unwrap_or(fallback.to_string());
    let width: u32 = arg(1, "640").parse().unwrap();
    let height: u32 = arg(2, "360").parse().unwrap();
    let codec = arg(3, "AV2X");
    let kbps: u64 = arg(4, "500").parse().unwrap();

    let factory = PeerConnectionFactory::default();
    let config = RtcConfiguration::default();
    let sender_pc = factory.create_peer_connection(config.clone()).unwrap();
    let receiver_pc = factory.create_peer_connection(config).unwrap();
    let (to_receiver, mut for_receiver) = mpsc::unbounded_channel();
    let (to_sender, mut for_sender) = mpsc::unbounded_channel();
    sender_pc.on_ice_candidate(Some(Box::new(move |c| drop(to_receiver.send(c)))));
    receiver_pc.on_ice_candidate(Some(Box::new(move |c| drop(to_sender.send(c)))));
    let (track_tx, mut track_rx) = mpsc::unbounded_channel();
    receiver_pc.on_track(Some(Box::new(move |event| drop(track_tx.send(event.track)))));

    let source = NativeVideoSource::new(VideoResolution { width: width, height: height }, false);
    let track = factory.create_video_track("camera", source.clone());
    let transceiver = sender_pc
        .add_transceiver(
            MediaStreamTrack::Video(track),
            RtpTransceiverInit {
                direction: RtpTransceiverDirection::SendOnly,
                stream_ids: vec!["camera".into()],
                send_encodings: vec![RtpEncodingParameters {
                    max_bitrate: Some(kbps * 1000),
                    max_framerate: Some(30.0),
                    ..Default::default()
                }],
            },
        )
        .unwrap();
    let wanted = format!("video/{codec}");
    let codecs: Vec<_> = factory
        .get_rtp_sender_capabilities(MediaType::Video)
        .codecs
        .into_iter()
        .filter(|c| {
            c.mime_type.eq_ignore_ascii_case(&wanted)
                || c.mime_type.eq_ignore_ascii_case("video/rtx")
        })
        .collect();
    assert!(
        codecs.iter().any(|c| c.mime_type.eq_ignore_ascii_case(&wanted)),
        "{codec} is not in this build"
    );
    transceiver.set_codec_preferences(codecs).unwrap();

    let offer = sender_pc.create_offer(OfferOptions::default()).await.unwrap();
    sender_pc.set_local_description(offer.clone()).await.unwrap();
    receiver_pc.set_remote_description(offer.clone()).await.unwrap();
    let answer = receiver_pc.create_answer(AnswerOptions::default()).await.unwrap();
    receiver_pc.set_local_description(answer.clone()).await.unwrap();
    sender_pc.set_remote_description(answer.clone()).await.unwrap();
    for line in answer.to_string().lines().filter(|l| l.starts_with("a=rtpmap")) {
        eprintln!("negotiated: {line}");
    }
    let (sender_ice, receiver_ice) = (sender_pc.clone(), receiver_pc.clone());
    tokio::spawn(async move {
        while let Some(c) = for_receiver.recv().await {
            let _ = receiver_ice.add_ice_candidate(c).await;
        }
    });
    tokio::spawn(async move {
        while let Some(c) = for_sender.recv().await {
            let _ = sender_ice.add_ice_candidate(c).await;
        }
    });

    std::thread::spawn(move || {
        let (w, h) = (width as usize, height as usize);
        let mut frame = vec![0u8; w * h * 3 / 2];
        let start = Instant::now();
        let mut input = std::io::stdin().lock();
        while input.read_exact(&mut frame).is_ok() {
            let mut buffer = I420Buffer::new(width, height);
            let (sy, su, sv) = buffer.strides();
            let (y, u, v) = buffer.data_mut();
            let (luma, chroma) = frame.split_at(w * h);
            let (cb, cr) = chroma.split_at(w * h / 4);
            copy_plane(y, sy as usize, luma, w, w);
            copy_plane(u, su as usize, cb, w / 2, w / 2);
            copy_plane(v, sv as usize, cr, w / 2, w / 2);
            let mut picture = VideoFrame::new(VideoRotation::VideoRotation0, &buffer);
            picture.timestamp_us = start.elapsed().as_micros() as i64;
            source.capture_frame(&picture);
        }
        std::process::exit(0);
    });

    let track = tokio::time::timeout(Duration::from_secs(10), track_rx.recv())
        .await
        .expect("no track arrived")
        .unwrap();
    let MediaStreamTrack::Video(track) = track else { panic!("not a video track") };
    let mut stream = NativeVideoStream::new(track);
    tokio::spawn(print_stats(sender_pc.clone(), receiver_pc.clone()));

    let mut output = std::io::stdout().lock();
    let mut packed = Vec::new();
    // Without a first picture the connection has failed: the caller tries again
    let mut wait = Duration::from_secs(6);
    while let Ok(Some(frame)) = tokio::time::timeout(wait, stream.next()).await {
        wait = Duration::from_secs(10);
        let picture = frame.buffer.to_i420();
        let (w, h) = (picture.width() as usize, picture.height() as usize);
        let (sy, su, sv) = picture.strides();
        let (y, u, v) = picture.data();
        packed.clear();
        packed.extend_from_slice(&(w as u32).to_le_bytes());
        packed.extend_from_slice(&(h as u32).to_le_bytes());
        for (plane, stride, width, height) in
            [(y, sy, w, h), (u, su, w / 2, h / 2), (v, sv, w / 2, h / 2)]
        {
            for line in plane.chunks(stride as usize).take(height) {
                packed.extend_from_slice(&line[..width]);
            }
        }
        if output.write_all(&packed).and_then(|_| output.flush()).is_err() {
            break;
        }
    }
    std::process::exit(3);
}
