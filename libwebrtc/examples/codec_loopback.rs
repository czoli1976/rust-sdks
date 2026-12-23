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

//! Sends a Y4M clip from one peer connection to another in this process, and
//! reports what the second one decoded.
//!
//! cargo run -p libwebrtc --example codec_loopback -- CLIP.y4m [CODEC] [SECONDS] [KBPS] [OUT.y4m]

use std::{
    collections::VecDeque,
    fs::File,
    io::{BufWriter, Write},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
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

struct Clip {
    width: u32,
    height: u32,
    frames: Vec<Vec<u8>>,
}

// 8-bit 4:2:0 only
fn read_y4m(path: &str) -> Clip {
    let data = std::fs::read(path).expect("cannot read the clip");
    let end = data.iter().position(|b| *b == b'\n').expect("not a Y4M file");
    let header = String::from_utf8_lossy(&data[..end]).to_string();
    let field = |c: char| header.split(' ').find_map(|f| f.strip_prefix(c)?.parse::<u32>().ok());
    let (width, height) = (field('W').expect("width"), field('H').expect("height"));
    let size = (width * height * 3 / 2) as usize;
    let mut frames = Vec::new();
    let mut at = end + 1;
    while frames.len() < 600 && at < data.len() {
        let line = data[at..].iter().position(|b| *b == b'\n').expect("frame header") + 1;
        if at + line + size > data.len() {
            break;
        }
        frames.push(data[at + line..at + line + size].to_vec());
        at += line + size;
    }
    Clip { width, height, frames }
}

fn to_i420(clip: &Clip, frame: &[u8]) -> I420Buffer {
    let mut buffer = I420Buffer::new(clip.width, clip.height);
    let (sy, su, sv) = buffer.strides();
    let (y, u, v) = buffer.data_mut();
    let (w, h) = (clip.width as usize, clip.height as usize);
    let (luma, chroma) = frame.split_at(w * h);
    let (cb, cr) = chroma.split_at(w * h / 4);
    for (plane, stride, source, width) in [(y, sy, luma, w), (u, su, cb, w / 2), (v, sv, cr, w / 2)]
    {
        for (to, from) in plane.chunks_mut(stride as usize).zip(source.chunks(width)) {
            to[..width].copy_from_slice(from);
        }
    }
    buffer
}

fn packed(buffer: &I420Buffer) -> Vec<u8> {
    let (w, h) = (buffer.width() as usize, buffer.height() as usize);
    let (sy, su, sv) = buffer.strides();
    let (y, u, v) = buffer.data();
    let mut out = Vec::with_capacity(w * h * 3 / 2);
    for (plane, stride, width, height) in
        [(y, sy, w, h), (u, su, w / 2, h / 2), (v, sv, w / 2, h / 2)]
    {
        for line in plane.chunks(stride as usize).take(height) {
            out.extend_from_slice(&line[..width]);
        }
    }
    out
}

fn luma_psnr(a: &[u8], b: &[u8], size: usize) -> f64 {
    let sum: u64 =
        a[..size].iter().zip(&b[..size]).map(|(x, y)| (x.abs_diff(*y) as u64).pow(2)).sum();
    10.0 * (255.0 * 255.0 * size as f64 / (sum as f64).max(1.0)).log10()
}

#[tokio::main]
async fn main() {
    env_logger::init();
    let args: Vec<String> = std::env::args().collect();
    let arg = |n: usize, fallback: &str| args.get(n).cloned().unwrap_or(fallback.to_string());
    let clip = Arc::new(read_y4m(args.get(1).expect("give a Y4M file")));
    let codec = arg(2, "AV2X");
    let seconds: u64 = arg(3, "10").parse().unwrap();
    let kbps: u64 = arg(4, "500").parse().unwrap();
    let mut output = args.get(5).map(|path| BufWriter::new(File::create(path).unwrap()));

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

    let source =
        NativeVideoSource::new(VideoResolution { width: clip.width, height: clip.height }, false);
    let track = factory.create_video_track("clip", source.clone());
    let transceiver = sender_pc
        .add_transceiver(
            MediaStreamTrack::Video(track),
            RtpTransceiverInit {
                direction: RtpTransceiverDirection::SendOnly,
                stream_ids: vec!["clip".into()],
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
        println!("negotiated: {line}");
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

    // The last source frames sent, to compare the received ones with
    let recent = Arc::new(Mutex::new(VecDeque::<usize>::new()));
    let sent = Arc::new(AtomicU64::new(0));
    let (feed_clip, feed_recent, feed_sent) = (clip.clone(), recent.clone(), sent.clone());
    let feeder = tokio::spawn(async move {
        let buffers: Vec<_> = feed_clip.frames.iter().map(|f| to_i420(&feed_clip, f)).collect();
        let mut tick = tokio::time::interval(Duration::from_micros(33_333));
        let start = Instant::now();
        // Forwards and backwards, so that there is no cut
        let period = (2 * buffers.len()).saturating_sub(2).max(1);
        for n in 0.. {
            tick.tick().await;
            let at = n % period;
            let index = if at < buffers.len() { at } else { period - at };
            {
                let mut recent = feed_recent.lock().unwrap();
                recent.push_back(index);
                if recent.len() > 60 {
                    recent.pop_front();
                }
            }
            let mut frame = VideoFrame::new(VideoRotation::VideoRotation0, &buffers[index]);
            frame.timestamp_us = start.elapsed().as_micros() as i64;
            source.capture_frame(&frame);
            feed_sent.fetch_add(1, Ordering::Relaxed);
        }
    });

    let track = tokio::time::timeout(Duration::from_secs(10), track_rx.recv())
        .await
        .expect("no track arrived")
        .unwrap();
    let MediaStreamTrack::Video(track) = track else { panic!("not a video track") };
    let mut stream = NativeVideoStream::new(track);
    let (mut frames, mut other_size, mut quality, mut first) = (0u64, 0u64, Vec::new(), None);
    let start = Instant::now();
    let luma = (clip.width * clip.height) as usize;
    while let Ok(Some(frame)) = tokio::time::timeout(
        Duration::from_secs(seconds).saturating_sub(start.elapsed()),
        stream.next(),
    )
    .await
    {
        first.get_or_insert_with(|| start.elapsed());
        let picture = frame.buffer.to_i420();
        if (picture.width(), picture.height()) == (clip.width, clip.height) {
            if output.is_some() || frames % 30 == 29 {
                let picture = packed(&picture);
                if frames % 30 == 29 {
                    let candidates = recent.lock().unwrap().clone();
                    let best = candidates
                        .iter()
                        .map(|i| luma_psnr(&clip.frames[*i], &picture, luma))
                        .fold(0.0, f64::max);
                    quality.push(best);
                }
                if let Some(output) = &mut output {
                    if frames == 0 {
                        writeln!(
                            output,
                            "YUV4MPEG2 W{} H{} F30:1 Ip C420",
                            clip.width, clip.height
                        )
                        .unwrap();
                    }
                    writeln!(output, "FRAME").unwrap();
                    output.write_all(&picture).unwrap();
                }
            }
        } else {
            other_size += 1;
        }
        frames += 1;
    }

    println!(
        "source {} frames, received {frames}, {other_size} of them in another size, first after {:?}",
        sent.load(Ordering::Relaxed),
        first
    );
    if !quality.is_empty() {
        println!(
            "luma PSNR: average {:.2} dB, lowest {:.2} dB, over {} frames",
            quality.iter().sum::<f64>() / quality.len() as f64,
            quality.iter().copied().fold(f64::MAX, f64::min),
            quality.len()
        );
    }
    for stat in transceiver.sender().get_stats().await.unwrap() {
        if let RtcStats::OutboundRtp(s) = stat {
            println!(
                "sender: {} {}x{}, {} frames, {} key frames, {:.0} kbps, {:.1} ms per encoded frame, limited by {:?}, nack {} pli {}",
                s.outbound.encoder_implementation,
                s.outbound.frame_width,
                s.outbound.frame_height,
                s.outbound.frames_encoded,
                s.outbound.key_frames_encoded,
                s.sent.bytes_sent as f64 * 8.0 / 1000.0 / start.elapsed().as_secs_f64(),
                s.outbound.total_encode_time * 1000.0 / s.outbound.frames_encoded.max(1) as f64,
                s.outbound.quality_limitation_reason,
                s.outbound.nack_count,
                s.outbound.pli_count,
            );
        }
    }
    for receiver in receiver_pc.receivers() {
        for stat in receiver.get_stats().await.unwrap() {
            if let RtcStats::InboundRtp(s) = stat {
                println!(
                    "receiver: {}, {} frames decoded, {} key frames, {} dropped, {} freezes, {:.1} ms per decoded frame",
                    s.inbound.decoder_implementation,
                    s.inbound.frames_decoded,
                    s.inbound.key_frames_decoded,
                    s.inbound.frames_dropped,
                    s.inbound.freeze_count,
                    s.inbound.total_decode_time * 1000.0 / s.inbound.frames_decoded.max(1) as f64,
                );
            }
        }
    }
    feeder.abort();
    sender_pc.close();
    receiver_pc.close();
    assert!(frames > 0, "nothing was decoded");
}
