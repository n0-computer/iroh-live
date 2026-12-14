//! The publish side's own transitions.

use std::{collections::HashMap, time::Duration};

use moq_ext_sources::SlotState;

use super::*;

const TIMEOUT: Duration = Duration::from_secs(10);

/// Waits until the broadcast's audio slot reads `state`.
async fn audio_becomes(broadcast: &LocalBroadcast, state: SlotState) {
    let mut status = broadcast.status();
    tokio::time::timeout(TIMEOUT, status.wait_for(|status| status.audio == state))
        .await
        .unwrap_or_else(|_| panic!("the audio slot never became {state:?}"))
        .expect("the broadcast is alive");
}

/// A replacement waits for its predecessor's track names.
///
/// The test holds the audio track lock itself. The new publish stays at
/// `Starting` until the test releases it. A second broadcast without the lock
/// shows that the first had time to start.
#[tokio::test]
async fn a_replacement_waits_for_the_track_names() {
    let broadcast = LocalBroadcast::new();
    let control = LocalBroadcast::new();
    let held = broadcast.shared.audio_tracks.clone().lock_owned().await;
    for target in [&broadcast, &control] {
        target
            .set_audio(
                AudioSource::tone(440.0, moq_audio::Layout::Mono).expect("the tone thread starts"),
                AudioEncoding::voice(),
            )
            .expect("a valid encoding");
    }

    audio_becomes(&control, SlotState::Running).await;
    assert_eq!(
        broadcast.status().borrow().audio,
        SlotState::Starting,
        "the publish created its track while the name was held"
    );
    assert!(
        broadcast.stats().audio.is_none(),
        "the publish started encoding while the name was held"
    );

    drop(held);
    audio_becomes(&broadcast, SlotState::Running).await;
}

/// Muting keeps the audio slot and its rendition, and holds across a new source.
#[tokio::test]
async fn muting_keeps_the_audio_and_outlives_its_source() {
    let broadcast = LocalBroadcast::new();
    let tone =
        || AudioSource::tone(440.0, moq_audio::Layout::Mono).expect("the tone thread starts");
    broadcast
        .set_audio(tone(), AudioEncoding::voice())
        .expect("a valid encoding");
    audio_becomes(&broadcast, SlotState::Running).await;
    broadcast.set_audio_muted(true);
    let status = broadcast.status().borrow().clone();
    assert!(status.audio_muted);
    assert_eq!(
        status.audio,
        SlotState::Running,
        "the mute stopped the audio"
    );
    assert!(status.renditions.contains_key("opus"));

    broadcast
        .set_audio(tone(), AudioEncoding::voice())
        .expect("a valid encoding");
    assert!(
        broadcast.status().borrow().audio_muted,
        "a new source unmuted the audio"
    );
    broadcast.set_audio_muted(false);
    assert!(!broadcast.status().borrow().audio_muted);
}

/// The default microphone publishes, and goes on through a mute.
#[cfg(feature = "capture")]
#[tokio::test]
#[ignore = "needs a microphone"]
async fn a_microphone_publishes_through_a_mute() {
    let broadcast = LocalBroadcast::new();
    let microphone = AudioSource::microphone(moq_audio::capture::Config::default())
        .await
        .expect("a microphone");
    broadcast
        .set_audio(microphone, AudioEncoding::music())
        .expect("a valid encoding");
    audio_becomes(&broadcast, SlotState::Running).await;
    let frames = || broadcast.stats().audio.map_or(0, |audio| audio.frames);
    let encoded_past = |count: u64| async move {
        tokio::time::timeout(TIMEOUT, async {
            while frames() <= count {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the microphone stopped at {count} frames"));
    };
    encoded_past(10).await;
    broadcast.set_audio_muted(true);
    encoded_past(frames() + 10).await;
    assert_eq!(broadcast.status().borrow().audio, SlotState::Running);
}

/// A second `set_audio` takes over the same track name and keeps publishing.
#[tokio::test]
async fn two_audio_sets_in_a_row_keep_publishing() {
    let broadcast = LocalBroadcast::new();
    let tone =
        || AudioSource::tone(440.0, moq_audio::Layout::Mono).expect("the tone thread starts");
    broadcast
        .set_audio(tone(), AudioEncoding::voice())
        .expect("valid");
    audio_becomes(&broadcast, SlotState::Running).await;
    broadcast
        .set_audio(tone(), AudioEncoding::voice())
        .expect("valid");
    audio_becomes(&broadcast, SlotState::Running).await;
    let frames = |broadcast: &LocalBroadcast| {
        broadcast
            .stats()
            .audio
            .map(|audio| audio.frames)
            .unwrap_or_default()
    };
    let before = frames(&broadcast);
    tokio::time::timeout(TIMEOUT, async {
        while frames(&broadcast) <= before + 5 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the replacement keeps encoding");
}

/// A cleared slot reports `Off` straight away, whatever its task was doing.
#[tokio::test]
async fn clearing_audio_turns_it_off() {
    let broadcast = LocalBroadcast::new();
    broadcast
        .set_audio(
            AudioSource::tone(440.0, moq_audio::Layout::Mono).expect("the tone thread starts"),
            AudioEncoding::voice(),
        )
        .expect("valid");
    audio_becomes(&broadcast, SlotState::Running).await;
    broadcast.clear_audio();
    assert_eq!(broadcast.status().borrow().audio, SlotState::Off);
    assert!(broadcast.stats().audio.is_none());
}

/// Closing ends every slot and the broadcast itself.
#[tokio::test]
async fn closing_finishes_the_broadcast() {
    let broadcast = LocalBroadcast::new();
    broadcast
        .set_audio(
            AudioSource::tone(440.0, moq_audio::Layout::Mono).expect("the tone thread starts"),
            AudioEncoding::voice(),
        )
        .expect("valid");
    audio_becomes(&broadcast, SlotState::Running).await;
    let consumer = broadcast.consume();
    broadcast.close();
    tokio::time::timeout(TIMEOUT, broadcast.closed())
        .await
        .expect("the close finished");
    tokio::time::timeout(TIMEOUT, consumer.closed())
        .await
        .expect("subscribers saw the end");
    assert!(matches!(
        broadcast.set_audio(
            AudioSource::tone(1.0, moq_audio::Layout::Mono).expect("the tone thread starts"),
            AudioEncoding::voice()
        ),
        Err(Error::Closed { .. })
    ));
}

/// A pushed audio source ends its slot once every sender is dropped.
#[tokio::test]
async fn a_pushed_audio_source_ends_when_its_senders_go() {
    let format = moq_ext_sources::AudioFormat {
        sample_rate: 48_000,
        layout: moq_audio::Layout::Mono,
    };
    let (sender, source) = AudioSource::push(format);
    let broadcast = LocalBroadcast::new();
    broadcast
        .set_audio(source, AudioEncoding::voice())
        .expect("valid");
    audio_becomes(&broadcast, SlotState::Running).await;
    let silence = bytes::Bytes::from(vec![0u8; 960 * 4]);
    sender
        .push(moq_audio::Frame::new(
            moq_net::Timestamp::from_micros(0).expect("0"),
            silence,
        ))
        .expect("the source is open");
    drop(sender);
    audio_becomes(&broadcast, SlotState::Ended).await;
}

/// The 48 kHz mono format of [`tone_frame`].
const TONE_FORMAT: moq_ext_sources::AudioFormat = moq_ext_sources::AudioFormat {
    sample_rate: 48_000,
    layout: moq_audio::Layout::Mono,
};

/// Returns 20 ms of a 440 Hz tone in [`TONE_FORMAT`], as little-endian `f32` bytes.
fn tone_frame() -> bytes::Bytes {
    (0..960)
        .flat_map(|index| {
            let phase = index as f32 * 440.0 * std::f32::consts::TAU / 48_000.0;
            (0.5 * phase.sin()).to_le_bytes()
        })
        .collect::<Vec<u8>>()
        .into()
}

/// Pushes a [`tone_frame`] stamped `micros` into `sender`.
fn push_tone(sender: &moq_ext_sources::FrameSender<moq_audio::Frame>, micros: u64) {
    let timestamp = moq_net::Timestamp::from_micros(micros).expect("in range");
    sender
        .push(moq_audio::Frame::new(timestamp, tone_frame()))
        .expect("the source is open");
}

/// Publishes a pushed PCM source in [`TONE_FORMAT`] and waits until it runs.
///
/// Returns its sender, and the timings of the broadcast, taken before it starts.
async fn publish_pushed(
    broadcast: &LocalBroadcast,
) -> (moq_ext_sources::FrameSender<moq_audio::Frame>, AudioTimings) {
    let (sender, source) = AudioSource::push(TONE_FORMAT);
    let timings = broadcast.audio_timings();
    broadcast
        .set_audio(source, AudioEncoding::pcm(TONE_FORMAT))
        .expect("valid");
    audio_becomes(broadcast, SlotState::Running).await;
    (sender, timings)
}

/// Returns the next timing of `timings`, failing the test after [`TIMEOUT`].
async fn next_timing(timings: &mut AudioTimings) -> AudioFrameTiming {
    tokio::time::timeout(TIMEOUT, timings.next())
        .await
        .expect("a timing within the timeout")
        .expect("the broadcast is alive")
}

/// Each pushed frame yields one timing with its timestamps, samples, format and packets.
#[tokio::test]
async fn audio_timings_cover_every_pushed_frame() {
    let broadcast = LocalBroadcast::new();
    let (sender, mut timings) = publish_pushed(&broadcast).await;

    const FRAMES: u64 = 10;
    let pushed_from = std::time::Instant::now();
    for index in 0..FRAMES {
        push_tone(&sender, 1_000_000 + index * 20_000);
    }
    let mut frames = Vec::new();
    for _ in 0..FRAMES {
        frames.push(next_timing(&mut timings).await);
    }

    for (index, timing) in frames.iter().enumerate() {
        assert_eq!(
            timing.source_timestamp.as_micros(),
            Ok(1_000_000 + index as u128 * 20_000)
        );
        assert_eq!(timing.samples, 960);
        assert_eq!(timing.format, TONE_FORMAT);
        assert_eq!(timing.discontinuity, index == 0, "frame {index}");
        assert_eq!(timing.dropped, 0);
        assert!(!timing.muted);
        let captured = timing
            .captured_at
            .expect("a pushed frame knows when it was pushed");
        assert!(captured >= pushed_from);
        assert!(captured <= timing.written_at);
        assert!(timing.written_at <= timing.encoded_at);
        // PCM in 20 ms packets: every 20 ms frame completes exactly one,
        // which also shows the catalog stats are found by the track name.
        assert_eq!(timing.packets, 1, "frame {index}");
        assert!(timing.encoded_bytes >= 960 * 2, "frame {index}: {timing:?}");
    }
    for pair in frames.windows(2) {
        assert!(pair[1].timestamp > pair[0].timestamp, "{pair:?}");
        assert!(pair[1].written_at >= pair[0].written_at);
    }
    assert!(timings.try_next().is_none());
    assert_eq!(timings.missed(), 0);
}

/// A muted frame is timed as muted, with the samples the source pushed.
#[tokio::test]
async fn audio_timings_mark_a_muted_frame() {
    let broadcast = LocalBroadcast::new();
    let (sender, mut timings) = publish_pushed(&broadcast).await;

    push_tone(&sender, 1_000_000);
    assert!(!next_timing(&mut timings).await.muted);
    broadcast.set_audio_muted(true);
    push_tone(&sender, 1_020_000);
    let muted = next_timing(&mut timings).await;
    assert!(muted.muted, "{muted:?}");
    assert_eq!(muted.samples, 960);
}

/// Closing the broadcast ends its timings after the ones already sent.
#[tokio::test]
async fn audio_timings_end_when_the_broadcast_closes() {
    let broadcast = LocalBroadcast::new();
    let (sender, mut timings) = publish_pushed(&broadcast).await;

    push_tone(&sender, 1_000_000);
    let frames = || broadcast.stats().audio.map_or(0, |audio| audio.frames);
    tokio::time::timeout(TIMEOUT, async {
        while frames() < 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the frame is encoded");
    broadcast.close();
    tokio::time::timeout(TIMEOUT, broadcast.closed())
        .await
        .expect("the broadcast finishes");

    // The handles are still alive, so only the close can end the stream.
    let timing = tokio::time::timeout(TIMEOUT, timings.next())
        .await
        .expect("a timing within the timeout");
    assert!(
        timing.is_some(),
        "the timing sent before the close comes first"
    );
    let end = tokio::time::timeout(TIMEOUT, timings.next())
        .await
        .expect("the stream ends after the close");
    assert_eq!(end, None);
    assert!(broadcast.audio_timings().try_next().is_none());
}

/// A generated tone is timed with rising timestamps, and a new source starts with a break.
#[tokio::test]
async fn audio_timings_follow_a_tone_across_sources() {
    let broadcast = LocalBroadcast::new();
    let mut timings = broadcast.audio_timings();
    let tone =
        || AudioSource::tone(440.0, moq_audio::Layout::Stereo).expect("the tone thread starts");
    broadcast
        .set_audio(tone(), AudioEncoding::voice())
        .expect("valid");
    let first = next_timing(&mut timings).await;
    assert!(first.discontinuity, "a publication starts with a break");
    let mut last = first;
    let mut packets = first.packets;
    for _ in 0..10 {
        let timing = next_timing(&mut timings).await;
        assert!(
            timing.timestamp > last.timestamp,
            "{last:?} then {timing:?}"
        );
        assert!(!timing.discontinuity, "{timing:?}");
        assert_eq!(timing.samples, 960, "the tone makes 20 ms frames");
        assert_eq!(timing.format.layout, moq_audio::Layout::Stereo);
        assert!(timing.captured_at.is_some());
        packets += timing.packets;
        last = timing;
    }
    assert!(
        packets >= 5,
        "Opus published {packets} packets for 11 frames"
    );

    broadcast
        .set_audio(tone(), AudioEncoding::voice())
        .expect("valid");
    tokio::time::timeout(TIMEOUT, async {
        while !timings.next().await.expect("alive").discontinuity {}
    })
    .await
    .expect("the new source starts with a break");
}

/// A stream that is never read loses old timings, and holds up neither the audio nor other streams.
#[tokio::test]
async fn stalled_audio_timings_do_not_hold_up_the_audio() {
    let broadcast = LocalBroadcast::new();
    drop(broadcast.audio_timings());
    let (sender, mut stalled) = publish_pushed(&broadcast).await;
    let frames = || broadcast.stats().audio.map_or(0, |audio| audio.frames);

    // Pushed in batches the publication keeps up with, so it loses nothing itself.
    const TOTAL: u64 = 600;
    let mut live = None;
    for batch in 0..TOTAL / 50 {
        if batch == TOTAL / 50 - 1 {
            // A stream taken late gets what is encoded from then on.
            live = Some(broadcast.audio_timings());
        }
        for index in batch * 50..(batch + 1) * 50 {
            push_tone(&sender, index * 20_000);
        }
        tokio::time::timeout(TIMEOUT, async {
            while frames() < (batch + 1) * 50 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the audio keeps encoding while a stream stalls");
    }
    assert_eq!(broadcast.stats().audio.expect("audio").dropped, 0);

    // The last frame's timing is the last one sent, so every stream has all of its own then.
    let mut live = live.expect("taken");
    let last = u128::from((TOTAL - 1) * 20_000);
    let mut seen = 0;
    while next_timing(&mut live).await.source_timestamp.as_micros() != Ok(last) {
        seen += 1;
    }
    assert!(
        seen >= 49,
        "the late stream saw {seen} timings before the last"
    );
    assert_eq!(live.missed(), 0);

    let mut kept = 0;
    while stalled.try_next().is_some() {
        kept += 1;
    }
    assert!(stalled.missed() > 0, "the stalled stream kept every timing");
    assert_eq!(kept + stalled.missed(), TOTAL);
}

/// Publishes `source` in [`TONE_FORMAT`] as PCM, and reads every packet of its track.
async fn publish_pcm(
    source: AudioSource,
) -> (
    LocalBroadcast,
    moq_mux::container::Consumer<moq_mux::container::legacy::Wire>,
) {
    let encoding = AudioEncoding::pcm(TONE_FORMAT);
    let name = encoding.track_name();
    let broadcast = LocalBroadcast::new();
    broadcast.set_audio(source, encoding).expect("valid");
    audio_becomes(&broadcast, SlotState::Running).await;
    let track = broadcast
        .consume()
        .track(&name)
        .expect("the track exists")
        // Every packet, rather than skipping to the newest group.
        .subscribe(moq_net::track::Subscription::default().with_ranges([
            moq_net::track::Range::from(moq_net::track::Start::Live {
                min: Some(Duration::from_secs(60)),
                max: Some(Duration::from_secs(60)),
            }),
        ]))
        .await
        .expect("subscribed");
    let reader = moq_mux::container::Consumer::new(
        track,
        moq_mux::container::legacy::Wire(moq_mux::container::Kind::Audio),
    );
    (broadcast, reader)
}

/// Publishes a ring source in [`TONE_FORMAT`] as PCM, and reads every packet of its track.
async fn ring_pcm() -> (
    moq_ext_sources::AudioRing,
    LocalBroadcast,
    moq_mux::container::Consumer<moq_mux::container::legacy::Wire>,
) {
    let (ring, source) = AudioSource::ring(TONE_FORMAT).expect("the drain thread starts");
    let (broadcast, reader) = publish_pcm(source).await;
    (ring, broadcast, reader)
}

/// Returns the PTS of every packet `reader` reads until the track ends, in microseconds.
async fn every_pts(
    mut reader: moq_mux::container::Consumer<moq_mux::container::legacy::Wire>,
) -> Vec<u128> {
    tokio::time::timeout(TIMEOUT, async {
        let mut all = Vec::new();
        while let Some(read) = reader.read().await.expect("readable") {
            if let moq_mux::container::Read::Frame { frame, .. } = read {
                all.push(frame.timestamp.as_micros().expect("scaled"));
            }
        }
        all
    })
    .await
    .expect("the track ends")
}

/// Pushes a 20 ms packet of silence at each of `stamps` from a plain thread, then drops the ring.
///
/// The packets fit in the ring together, so none is refused however late
/// the drain runs.
fn push_from_thread(
    mut ring: moq_ext_sources::AudioRing,
    stamps: impl IntoIterator<Item = u64> + Send + 'static,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let packet = [0.0f32; 960];
        for micros in stamps {
            let timestamp = moq_net::Timestamp::from_micros(micros).expect("in range");
            ring.push(&packet, timestamp).expect("room");
        }
    })
}

/// Packets pushed from a plain thread go out in order, and the source ends with the ring.
#[tokio::test]
async fn a_ring_source_publishes_its_packets_in_order() {
    let (ring, broadcast, reader) = ring_pcm().await;
    let pusher = push_from_thread(ring, (0..25).map(|index| index * 20_000));
    let pts = every_pts(reader).await;
    pusher.join().expect("the pusher");
    audio_becomes(&broadcast, SlotState::Ended).await;
    assert_eq!(pts.len(), 25, "every 20 ms packet went out");
    for pair in pts.windows(2) {
        assert_eq!(pair[1] - pair[0], 20_000, "packets stay 20 ms apart");
    }
}

/// A jump in the pushed timestamps stays in the PTS, so later audio keeps its place.
#[tokio::test]
async fn a_timestamp_jump_leaves_a_gap() {
    let (ring, _broadcast, reader) = ring_pcm().await;
    let stamps = (0..5).chain(10..15).map(|index| index * 20_000);
    let pusher = push_from_thread(ring, stamps);
    let pts = every_pts(reader).await;
    pusher.join().expect("the pusher");
    let steps: Vec<u128> = pts.windows(2).map(|pair| pair[1] - pair[0]).collect();
    let mut expected = vec![20_000; 9];
    expected[4] = 120_000;
    assert_eq!(steps, expected, "the 100 ms pause is kept");
}

/// Publishes a pushed source in [`TONE_FORMAT`] as PCM, and reads every packet of its track.
async fn pushed_pcm() -> (
    moq_ext_sources::FrameSender<moq_audio::Frame>,
    LocalBroadcast,
    moq_mux::container::Consumer<moq_mux::container::legacy::Wire>,
) {
    let (sender, source) = AudioSource::push(TONE_FORMAT);
    let (broadcast, reader) = publish_pcm(source).await;
    (sender, broadcast, reader)
}

/// Returns `frames` of PCM silence stamped `micros`.
fn silence(micros: u64, frames: usize) -> moq_audio::Frame {
    moq_audio::Frame::new(
        moq_net::Timestamp::from_micros(micros).expect("in range"),
        bytes::Bytes::from(vec![0u8; frames * 4]),
    )
}

/// Returns the PTS of the next packet `reader` reads, in microseconds.
async fn next_pts(
    reader: &mut moq_mux::container::Consumer<moq_mux::container::legacy::Wire>,
) -> u128 {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if let moq_mux::container::Read::Frame { frame, .. } =
                reader.read().await.expect("readable").expect("open")
            {
                return frame.timestamp.as_micros().expect("scaled");
            }
        }
    })
    .await
    .expect("a packet")
}

/// A publish that falls behind its pushed source resumes at the timestamp
/// of the first frame after the loss, so the lost time stays in the PTS
/// rather than being squeezed out of the sample count.
#[tokio::test]
async fn a_pushed_source_resumes_at_its_timestamp_after_a_lag() {
    let (sender, broadcast, mut reader) = pushed_pcm().await;
    sender.push(silence(0, 960)).expect("open");
    let first = next_pts(&mut reader).await;
    // 600 ms in 2 ms frames, more than the fan-out holds, all pushed before
    // the publish task runs again.
    for index in 0..300 {
        sender
            .push(silence(20_000 + index * 2_000, 96))
            .expect("open");
    }
    let next = next_pts(&mut reader).await;
    let lost = broadcast.stats().audio.expect("audio stats").dropped;
    assert!(lost > 0, "the publish never fell behind");
    // Each lost frame is 2 ms the PTS skips.
    assert_eq!(next - first, 20_000 + u128::from(lost) * 2_000);
}

/// A pushed source whose timeline breaks, as when an application pushes
/// another device into it, continues at the broadcast clock rather than
/// where the sample count of the old timeline ends.
#[tokio::test]
async fn a_pushed_source_resumes_at_the_clock_after_its_timeline_breaks() {
    let (sender, _broadcast, mut reader) = pushed_pcm().await;
    sender.push(silence(10_000_000, 960)).expect("open");
    let first = next_pts(&mut reader).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    // Back to zero: another timeline.
    sender.push(silence(0, 960)).expect("open");
    let next = next_pts(&mut reader).await;
    assert!(
        next - first >= 400_000,
        "resumed {} ms after the first packet",
        (next - first) / 1000
    );
}

/// Publishes `source` as the one rendition `rendition`, watches it, and waits until it sent frames.
///
/// Returns the broadcast, the rendition's track name, and the subscription that watches it.
async fn watch_until_sent(
    source: VideoSource,
    rendition: crate::VideoRendition,
) -> (LocalBroadcast, String, impl Sized) {
    let broadcast = LocalBroadcast::new();
    broadcast
        .set_video(source, crate::VideoEncoding::single(rendition))
        .expect("a valid encoding");
    let name = tokio::time::timeout(TIMEOUT, async {
        loop {
            if let Some(name) = broadcast.stats().renditions.keys().next() {
                return name.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the rendition starts");
    let track = broadcast.consume().track(&name).expect("the track exists");
    let subscribing = track.subscribe(None);
    tokio::time::timeout(TIMEOUT, async {
        while sent(&broadcast, &name).frames == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the rendition counts its frames");
    (broadcast, name, subscribing)
}

/// Returns the catalog's counters of the track rendition `name` publishes.
fn sent(broadcast: &LocalBroadcast, name: &str) -> hang::stats::Rendition {
    let stats = broadcast.stats();
    stats
        .sent
        .get(&stats.renditions[name].track)
        .cloned()
        .unwrap_or_default()
}

/// A watched rendition's frame counter comes from the catalog's counters of its track.
#[tokio::test]
async fn a_watched_rendition_counts_its_frames() {
    let source = VideoSource::test_pattern(
        moq_video::Size::new(320, 180),
        moq_video::FrameRate::new(30, 1).expect("a valid rate"),
    )
    .expect("the pattern thread starts");
    let (broadcast, name, _subscribing) =
        watch_until_sent(source, crate::VideoRendition::new("180p")).await;
    assert!(sent(&broadcast, &name).bytes > 0);
}

/// A rendition smaller than its source encodes frames the encoder scales across the SD boundary.
///
/// The encoder's thread scales the unlabelled 720p frames to 180p and labels
/// them with the space 720p implies, which differs from the one 180p implies.
/// The rendition takes that label instead of failing on a color mismatch.
#[tokio::test]
async fn a_rendition_smaller_than_its_source_encodes_scaled_frames() {
    let size = moq_video::Size::new(1280, 720);
    let rate = moq_video::FrameRate::new(30, 1).expect("a valid rate");
    let (sender, source) = VideoSource::push(moq_ext_sources::VideoFormat { size, rate });
    let pushing = tokio::spawn(async move {
        let clock = moq_mux::Clock::new();
        let mut tick = tokio::time::interval(Duration::from_millis(33));
        loop {
            tick.tick().await;
            let pixels = vec![0x80; moq_video::I420::len(size).expect("a valid size")];
            let picture = moq_video::I420::new(size, pixels).expect("a whole picture");
            assert_eq!(picture.color(), None, "the frame names no space");
            let frame = moq_video::Frame::new(clock.now(), moq_video::Surface::I420(picture));
            if sender.push(frame).is_err() {
                return;
            }
        }
    });
    let mut rendition = crate::VideoRendition::new("180p");
    rendition.size = Some(moq_video::Size::new(320, 180));
    let (broadcast, name, _subscribing) = watch_until_sent(source, rendition).await;
    assert_eq!(
        broadcast.stats().renditions[&name].size,
        Some(moq_video::Size::new(320, 180))
    );
    assert!(
        matches!(
            broadcast.status().borrow().renditions.get(&name),
            Some(crate::RenditionState::Encoding { .. })
        ),
        "the rendition encodes"
    );
    pushing.abort();
}

/// A source whose frames change size mid-stream, as a reopened capture's do, keeps encoding at the track's size.
#[tokio::test]
async fn a_source_that_changes_size_keeps_encoding() {
    let opened = moq_video::Size::new(320, 180);
    let resized = moq_video::Size::new(400, 300);
    let rate = moq_video::FrameRate::new(30, 1).expect("a valid rate");
    let (sender, source) = VideoSource::push(moq_ext_sources::VideoFormat { size: opened, rate });
    let (resize, mut resizing) = tokio::sync::watch::channel(false);
    let pushing = tokio::spawn(async move {
        let clock = moq_mux::Clock::new();
        let mut tick = tokio::time::interval(Duration::from_millis(33));
        loop {
            tick.tick().await;
            let size = if *resizing.borrow_and_update() {
                resized
            } else {
                opened
            };
            let pixels = vec![0x80; moq_video::I420::len(size).expect("a valid size")];
            let picture = moq_video::I420::new(size, pixels).expect("a whole picture");
            let frame = moq_video::Frame::new(clock.now(), moq_video::Surface::I420(picture));
            if sender.push(frame).is_err() {
                return;
            }
        }
    });
    let (broadcast, name, _subscribing) =
        watch_until_sent(source, crate::VideoRendition::new("180p")).await;
    resize.send_replace(true);
    let before = sent(&broadcast, &name).frames;
    tokio::time::timeout(TIMEOUT, async {
        while sent(&broadcast, &name).frames < before + 10 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the rendition goes on after the resize");
    assert_eq!(broadcast.stats().renditions[&name].size, Some(opened));
    assert!(
        matches!(
            broadcast.status().borrow().renditions.get(&name),
            Some(crate::RenditionState::Encoding { .. })
        ),
        "the rendition encodes"
    );
    pushing.abort();
}

/// A value track carries its newest value to a reader, and refuses a taken name and a closed broadcast.
#[tokio::test]
async fn a_value_track_reaches_a_reader_of_the_broadcast() {
    let broadcast = LocalBroadcast::new();
    let writer = broadcast.value_track::<u32>("control").expect("a new name");
    // Two scalar updates with no pause, so most likely in one millisecond.
    writer.update(&30).expect("write");
    writer.update(&60).expect("write");

    let track = broadcast.consume().track("control").expect("the track");
    let mut reader = moq_json::snapshot::Consumer::<u32>::new(track, Default::default());
    let newest = tokio::time::timeout(TIMEOUT, reader.latest())
        .await
        .expect("a value in time")
        .expect("a readable track")
        .expect("the track is open");
    assert_eq!(newest.value, 60, "the newest value, not an older one");

    assert!(
        broadcast.value_track::<u32>("control").is_err(),
        "a second track took a taken name"
    );
    broadcast.close();
    assert!(
        matches!(
            broadcast.value_track::<u32>("other"),
            Err(Error::Closed { .. })
        ),
        "a closed broadcast took a track"
    );
}

/// The broadcast hands back the raw sources it encodes, and nothing once cleared.
#[tokio::test]
async fn the_broadcast_hands_back_its_sources() {
    let broadcast = LocalBroadcast::new();
    assert!(broadcast.video_source().is_none());
    assert!(broadcast.audio_source().is_none());

    let video = VideoSource::test_pattern(
        moq_video::Size::new(320, 180),
        moq_video::FrameRate::new(30, 1).expect("a valid rate"),
    )
    .expect("the pattern thread starts");
    broadcast
        .set_video(
            video,
            crate::VideoEncoding::single(crate::VideoRendition::new("180p")),
        )
        .expect("a valid encoding");
    let audio = AudioSource::tone(440.0, moq_audio::Layout::Mono).expect("the tone thread starts");
    broadcast
        .set_audio(audio, AudioEncoding::voice())
        .expect("a valid encoding");
    let kept = broadcast.video_source().expect("the video source");
    assert_eq!(kept.format().size, moq_video::Size::new(320, 180));
    assert_eq!(
        broadcast.audio_source().expect("the audio source").label(),
        "tone"
    );

    broadcast.clear_video();
    broadcast.clear_audio();
    assert!(broadcast.video_source().is_none());
    assert!(broadcast.audio_source().is_none());

    // A pre-encoded stream has no raw source to hand back.
    broadcast
        .set_encoded_video(moq_ext_sources::EncodedVideo::AnnexB(Box::pin(
            n0_future::stream::empty(),
        )))
        .expect("open");
    assert!(broadcast.video_source().is_none());
}

/// The spacing of the frames a keyframe test pushes once its renditions run, a little over 30 fps.
const STEP: u64 = 34_000;

/// Returns a grey 320x180 frame stamped at `micros`.
fn grey(micros: u64) -> moq_video::Frame {
    let size = moq_video::Size::new(320, 180);
    let pixels = vec![0x80; moq_video::I420::len(size).expect("a valid size")];
    let picture = moq_video::I420::new(size, pixels).expect("a whole picture");
    let timestamp = moq_net::Timestamp::from_micros(micros).expect("in range");
    moq_video::Frame::new(timestamp, moq_video::Surface::I420(picture))
}

/// Returns the catalog's counters of every rendition in `names`.
fn sent_all(broadcast: &LocalBroadcast, names: &[String]) -> Vec<hang::stats::Rendition> {
    names.iter().map(|name| sent(broadcast, name)).collect()
}

/// Waits until `grew` holds for the counters of every rendition in `names` against `before`.
async fn until_every(
    broadcast: &LocalBroadcast,
    names: &[String],
    before: &[hang::stats::Rendition],
    grew: impl Fn(&hang::stats::Rendition, &hang::stats::Rendition) -> bool,
) {
    tokio::time::timeout(TIMEOUT, async {
        while !sent_all(broadcast, names)
            .iter()
            .zip(before)
            .all(|(now, before)| grew(now, before))
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the renditions published in time");
}

/// Encodes the 320x180 source behind `sender` into `renditions`, and waits until every one publishes.
///
/// Then it asks for a keyframe and pushes one more frame, later than any
/// rendition's frame interval, and waits until every rendition published a
/// keyframe for it. Since only that frame carries the request, no frame of
/// the start is still on its way after that. Returns the broadcast, the
/// timestamp of that frame in microseconds, and the subscriptions that watch
/// the renditions.
async fn settled_ladder(
    sender: &moq_ext_sources::FrameSender<moq_video::Frame>,
    source: VideoSource,
    renditions: Vec<crate::VideoRendition>,
) -> (LocalBroadcast, u64, Vec<impl Sized>) {
    let clock = moq_mux::Clock::new();
    let names: Vec<String> = renditions
        .iter()
        .map(|rendition| rendition.name.clone())
        .collect();
    let broadcast = LocalBroadcast::new();
    broadcast
        .set_video(source, crate::VideoEncoding::ladder(renditions))
        .expect("a valid encoding");
    let push_now = || {
        let micros = super::micros(clock.now()) as u64;
        sender.push(grey(micros)).expect("the source is open");
        micros
    };
    let mut last = 0;
    tokio::time::timeout(TIMEOUT, async {
        while broadcast.stats().renditions.len() < names.len() {
            last = push_now();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the renditions start");
    let mut subscriptions = Vec::new();
    for name in &names {
        let track = &broadcast.stats().renditions[name].track;
        let track = broadcast.consume().track(track).expect("the track exists");
        subscriptions.push(track.subscribe(None));
    }
    tokio::time::timeout(TIMEOUT, async {
        while sent_all(&broadcast, &names)
            .iter()
            .any(|sent| sent.frames == 0)
        {
            last = push_now();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("every rendition encodes");

    let before = sent_all(&broadcast, &names);
    sender.request_keyframe();
    let marker = last + 100_000;
    sender.push(grey(marker)).expect("the source is open");
    until_every(&broadcast, &names, &before, |now, before| {
        now.keyframes > before.keyframes
    })
    .await;
    (broadcast, marker, subscriptions)
}

/// Returns a rendition that keys every ten seconds on its own, so every other keyframe is a requested one.
fn rarely_keyed(name: &str) -> crate::VideoRendition {
    let mut rendition = crate::VideoRendition::new(name);
    rendition.config.join = Duration::from_secs(10);
    rendition
}

/// A producer's keyframe request makes the next frame it pushes a keyframe on every rendition.
///
/// Each frame is pushed once both renditions published the previous one, so
/// none is skipped, and the keyframe spacing of each rendition is the spacing
/// of the two requested frames.
#[tokio::test]
async fn a_keyframe_request_keys_the_next_frame_on_every_rendition() {
    let size = moq_video::Size::new(320, 180);
    let rate = moq_video::FrameRate::new(30, 1).expect("a valid rate");
    let (sender, source) = VideoSource::push(moq_ext_sources::VideoFormat { size, rate });
    let renditions = vec![
        rarely_keyed("full"),
        rarely_keyed("small").with_size(moq_video::Size::new(160, 90)),
    ];
    let names = ["full".to_string(), "small".to_string()];
    let (broadcast, mut last, _subscriptions) = settled_ladder(&sender, source, renditions).await;
    let start = sent_all(&broadcast, &names);

    let requested = [3, 9];
    for index in 0..12 {
        let before = sent_all(&broadcast, &names);
        if requested.contains(&index) {
            sender.request_keyframe();
        }
        last += STEP;
        sender.push(grey(last)).expect("the source is open");
        until_every(&broadcast, &names, &before, |now, before| {
            now.frames > before.frames
        })
        .await;
        if requested.contains(&index) {
            until_every(&broadcast, &names, &before, |now, before| {
                now.keyframes > before.keyframes
            })
            .await;
        }
    }

    let stats = broadcast.stats();
    for (name, start) in names.iter().zip(start) {
        assert_eq!(
            sent(&broadcast, name).keyframes,
            start.keyframes + 2,
            "{name} keyed on the requested frames only"
        );
        assert_eq!(
            stats.renditions[name].keyframe_interval,
            Some(Duration::from_micros(6 * STEP)),
            "{name} keyed on the two requested frames"
        );
    }
}

/// A request before a frame that a rendition's frame-rate cap drops keys the next frame that rendition encodes.
///
/// The `half` rendition keeps a frame at most every 1/15 s, so of the frames
/// [`STEP`] apart it drops the first after the start and keeps the second.
/// The `full` rendition encodes every frame and shows when one was read.
#[tokio::test]
async fn a_keyframe_request_survives_a_frame_the_rate_cap_drops() {
    let size = moq_video::Size::new(320, 180);
    let rate = moq_video::FrameRate::new(30, 1).expect("a valid rate");
    let (sender, source) = VideoSource::push(moq_ext_sources::VideoFormat { size, rate });
    let capped = moq_video::FrameRate::new(15, 1).expect("a valid rate");
    let renditions = vec![rarely_keyed("full"), rarely_keyed("half").with_rate(capped)];
    let names = ["full".to_string(), "half".to_string()];
    let (broadcast, marker, _subscriptions) = settled_ladder(&sender, source, renditions).await;
    let [full, half] = [&names[0], &names[1]];
    let start = sent_all(&broadcast, &names);

    // Requested, and dropped by the half rendition.
    sender.request_keyframe();
    sender
        .push(grey(marker + STEP))
        .expect("the source is open");
    until_every(&broadcast, &names[..1], &start[..1], |now, before| {
        now.keyframes > before.keyframes
    })
    .await;
    // Not requested, and the first frame the half rendition encodes after the request.
    let before = sent_all(&broadcast, &names);
    sender
        .push(grey(marker + 2 * STEP))
        .expect("the source is open");
    until_every(&broadcast, &names, &before, |now, before| {
        now.frames > before.frames
    })
    .await;
    until_every(&broadcast, &names[1..], &start[1..], |now, before| {
        now.keyframes > before.keyframes
    })
    .await;

    assert_eq!(
        sent(&broadcast, half).frames,
        start[1].frames + 1,
        "the half rendition dropped the requested frame"
    );
    assert_eq!(
        sent(&broadcast, full).keyframes,
        start[0].keyframes + 1,
        "the full rendition keyed the requested frame only"
    );
    let stats = broadcast.stats();
    assert_eq!(
        stats.renditions[half].keyframe_interval,
        Some(Duration::from_micros(2 * STEP)),
        "the half rendition keyed the frame after the dropped one"
    );
    assert_eq!(
        stats.renditions[full].keyframe_interval,
        Some(Duration::from_micros(STEP)),
        "the full rendition keyed the requested frame"
    );
}

/// Returns the next timing of `timings`, failing the test after [`TIMEOUT`].
async fn next_video_timing(timings: &mut VideoTimings) -> VideoFrameTiming {
    tokio::time::timeout(TIMEOUT, timings.next())
        .await
        .expect("a video timing within the timeout")
        .expect("the broadcast is alive")
}

/// Publishes the 320x180 source behind `sender` as `renditions`, watches every one, and waits for a timing of each.
///
/// Returns the broadcast, its timings, taken before the video starts, the
/// first timing of each rendition, the timestamp of the last frame pushed in
/// microseconds, and the subscriptions.
async fn timed_ladder(
    sender: &moq_ext_sources::FrameSender<moq_video::Frame>,
    source: VideoSource,
    renditions: Vec<crate::VideoRendition>,
) -> (
    LocalBroadcast,
    VideoTimings,
    HashMap<String, VideoFrameTiming>,
    u64,
    Vec<impl Sized>,
) {
    let names: Vec<String> = renditions
        .iter()
        .map(|rendition| rendition.name.clone())
        .collect();
    let broadcast = LocalBroadcast::new();
    let mut timings = broadcast.video_timings();
    broadcast
        .set_video(source, crate::VideoEncoding::ladder(renditions))
        .expect("a valid encoding");
    let clock = moq_mux::Clock::new();
    let mut last = 0;
    let mut push_now = || {
        last = super::micros(clock.now()) as u64;
        sender.push(grey(last)).expect("the source is open");
    };
    tokio::time::timeout(TIMEOUT, async {
        while broadcast.stats().renditions.len() < names.len() {
            push_now();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the renditions start");
    let mut subscriptions = Vec::new();
    for name in &names {
        let track = &broadcast.stats().renditions[name].track;
        let track = broadcast.consume().track(track).expect("the track exists");
        subscriptions.push(track.subscribe(None));
    }
    let mut first = HashMap::new();
    tokio::time::timeout(TIMEOUT, async {
        while first.len() < names.len() {
            push_now();
            tokio::time::sleep(Duration::from_millis(20)).await;
            while let Some(timing) = timings.try_next() {
                first.entry(timing.rendition.to_string()).or_insert(timing);
            }
        }
    })
    .await
    .expect("every rendition is timed");
    // The frames pushed so far are encoded, and their timings read, once
    // none came for a while.
    while let Ok(timing) = tokio::time::timeout(Duration::from_millis(300), timings.next()).await {
        timing.expect("the broadcast is alive");
    }
    (broadcast, timings, first, last, subscriptions)
}

/// Every frame a watched rendition encodes is timed once, with its timestamps, size, bytes and keyframe flag.
///
/// Each frame is pushed once the previous one was timed, so none is dropped,
/// and the frames the producer asked to key are the only keyframes.
#[tokio::test]
async fn video_timings_cover_every_encoded_frame() {
    let size = moq_video::Size::new(320, 180);
    let rate = moq_video::FrameRate::new(30, 1).expect("a valid rate");
    let (sender, source) = VideoSource::push(moq_ext_sources::VideoFormat { size, rate });
    let (_broadcast, mut timings, first, mut last, _subscriptions) =
        timed_ladder(&sender, source, vec![rarely_keyed("full")]).await;
    let first = &first["full"];
    assert!(first.discontinuity, "a publication starts with a break");
    assert!(first.keyframe, "a fresh encoder opens with a keyframe");

    let requested = [3, 9];
    let mut frames = Vec::new();
    let pushed_from = std::time::Instant::now();
    for index in 0..12 {
        if requested.contains(&index) {
            sender.request_keyframe();
        }
        last += STEP;
        sender.push(grey(last)).expect("the source is open");
        let timing = next_video_timing(&mut timings).await;
        assert_eq!(
            timing.source_timestamp.as_micros(),
            Ok(u128::from(last)),
            "frame {index} is timed before the next is pushed"
        );
        frames.push(timing);
    }

    for (index, timing) in frames.iter().enumerate() {
        assert_eq!(&*timing.rendition, "full");
        assert_eq!(timing.size, size);
        assert_eq!(
            timing.keyframe,
            requested.contains(&index),
            "frame {index}: {timing:?}"
        );
        assert!(!timing.discontinuity, "frame {index}: {timing:?}");
        assert_eq!((timing.dropped, timing.skipped), (0, 0), "frame {index}");
        assert!(timing.encoded_bytes > 0, "frame {index}: {timing:?}");
        // A grey picture codes to little, and nothing at 320x180 comes near a raw frame.
        assert!(
            timing.encoded_bytes < 320 * 180,
            "frame {index}: {timing:?}"
        );
        let captured = timing
            .captured_at
            .expect("a pushed frame knows when it was pushed");
        assert!(captured >= pushed_from);
        assert!(captured <= timing.written_at);
        assert!(timing.written_at <= timing.encoded_at);
    }
    for pair in frames.windows(2) {
        assert!(pair[1].timestamp > pair[0].timestamp, "{pair:?}");
        assert_eq!(
            super::micros(pair[1].timestamp) - super::micros(pair[0].timestamp),
            u128::from(STEP),
            "the broadcast keeps the source's spacing"
        );
    }
    let keyframes: Vec<_> = frames.iter().filter(|timing| timing.keyframe).collect();
    assert!(
        keyframes
            .iter()
            .all(|timing| timing.encoded_bytes > frames[1].encoded_bytes),
        "a keyframe codes to more than a delta of the same picture"
    );
    assert!(timings.try_next().is_none());
    assert_eq!(timings.missed(), 0);
}

/// Each rendition of a ladder times a picture on its own, and a capped one counts the frames it leaves out.
#[tokio::test]
async fn video_timings_tell_the_renditions_apart() {
    let size = moq_video::Size::new(320, 180);
    let rate = moq_video::FrameRate::new(30, 1).expect("a valid rate");
    let (sender, source) = VideoSource::push(moq_ext_sources::VideoFormat { size, rate });
    let small = moq_video::Size::new(160, 90);
    let capped = moq_video::FrameRate::new(15, 1).expect("a valid rate");
    let renditions = vec![
        rarely_keyed("full"),
        rarely_keyed("half").with_size(small).with_rate(capped),
    ];
    let (_broadcast, mut timings, _first, mut last, _subscriptions) =
        timed_ladder(&sender, source, renditions).await;

    // Frames STEP apart, a little over 30 fps: the half rendition keeps
    // every other one. Each is pushed STEP after the last, and once the full
    // rendition timed the last, so the half rendition keeps up too.
    const FRAMES: usize = 12;
    let mut full = Vec::new();
    let mut half = Vec::new();
    while full.len() < FRAMES {
        tokio::time::sleep(Duration::from_micros(STEP)).await;
        last += STEP;
        sender.push(grey(last)).expect("the source is open");
        loop {
            let timing = next_video_timing(&mut timings).await;
            let done = timing.source_timestamp.as_micros() == Ok(u128::from(last))
                && &*timing.rendition == "full";
            match &*timing.rendition {
                "full" => full.push(timing),
                "half" => half.push(timing),
                other => panic!("a timing of an unknown rendition {other}"),
            }
            if done {
                break;
            }
        }
    }
    // The half rendition may still be on the last frame.
    tokio::time::sleep(Duration::from_millis(200)).await;
    while let Some(timing) = timings.try_next() {
        assert_eq!(&*timing.rendition, "half");
        half.push(timing);
    }

    assert!(full.iter().all(|timing| timing.size == size));
    assert!(full.iter().all(|timing| timing.skipped == 0));
    assert!(half.iter().all(|timing| timing.size == small));
    assert!(
        (FRAMES / 2 - 1..=FRAMES / 2 + 1).contains(&half.len()),
        "the half rendition encoded {} of {FRAMES} frames: {half:?}",
        half.len()
    );
    let accounted: u64 = half
        .iter()
        .map(|timing| 1 + timing.skipped + timing.dropped)
        .sum();
    assert!(
        accounted.abs_diff(FRAMES as u64) <= 1,
        "the half rendition accounts for {accounted} of {FRAMES} frames: {half:?}"
    );
    // Every picture the half rendition encoded, the full one did too, at the same timestamp.
    for timing in &half {
        assert!(
            full.iter().any(|full| full.timestamp == timing.timestamp
                && full.source_timestamp == timing.source_timestamp),
            "{timing:?}"
        );
    }
}

/// A stream that is never read loses old timings, and holds up neither the video nor other streams.
#[tokio::test]
async fn stalled_video_timings_do_not_hold_up_the_video() {
    let size = moq_video::Size::new(320, 180);
    let rate = moq_video::FrameRate::new(30, 1).expect("a valid rate");
    let (sender, source) = VideoSource::push(moq_ext_sources::VideoFormat { size, rate });
    let (broadcast, mut stalled, _first, mut last, _subscriptions) =
        timed_ladder(&sender, source, vec![rarely_keyed("full")]).await;
    let track = broadcast.stats().renditions["full"].track.clone();
    let frames = || {
        broadcast
            .stats()
            .sent
            .get(&track)
            .map_or(0, |sent| sent.frames)
    };

    // More frames than the stream holds, each pushed once the last was published.
    let clock = moq_mux::Clock::new();
    const TOTAL: u64 = 600;
    let mut live = None;
    for index in 0..TOTAL {
        if index == TOTAL - 50 {
            // A stream taken late gets what is encoded from then on. The
            // previous frame's timing went out right after it was published,
            // which holds on the current-thread runtime `tokio::test` uses.
            // On several threads the late stream could catch it too.
            live = Some(broadcast.video_timings());
        }
        let before = frames();
        // On the clock, so the source's timeline never runs ahead of the broadcast's.
        last = (super::micros(clock.now()) as u64).max(last + 1_000);
        sender.push(grey(last)).expect("the source is open");
        tokio::time::timeout(TIMEOUT, async {
            while frames() <= before {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the video keeps encoding while a stream stalls");
    }

    let mut live = live.expect("taken");
    let mut seen = 0;
    loop {
        let timing = next_video_timing(&mut live).await;
        seen += 1;
        assert_eq!(timing.dropped, 0, "{timing:?}");
        if timing.source_timestamp.as_micros() == Ok(u128::from(last)) {
            break;
        }
    }
    assert_eq!(
        seen, 50,
        "the late stream saw every frame since it was taken"
    );
    assert_eq!(live.missed(), 0);

    let mut kept = 0;
    while stalled.try_next().is_some() {
        kept += 1;
    }
    assert!(stalled.missed() > 0, "the stalled stream kept every timing");
    assert_eq!(kept + stalled.missed(), TOTAL);
}

/// Returns the MP4 file `data` with its video track turned into a `free` box.
///
/// The box keeps its size, so every sample offset stays valid.
#[cfg(feature = "file")]
fn without_video(mut data: Vec<u8>) -> Vec<u8> {
    let size = |data: &[u8], at: usize| {
        u32::from_be_bytes(data[at..at + 4].try_into().expect("four bytes")) as usize
    };
    let mut moov = 0;
    while &data[moov + 4..moov + 8] != b"moov" {
        moov += size(&data, moov);
    }
    let mut child = moov + 8;
    while child < moov + size(&data, moov) {
        let trak = &data[child..child + size(&data, child)];
        // `hdlr`, then a version, flags and a predefined word before the handler type.
        let video = trak
            .windows(16)
            .any(|bytes| &bytes[..4] == b"hdlr" && &bytes[12..] == b"vide");
        if &trak[4..8] == b"trak" && video {
            data[child + 4..child + 8].copy_from_slice(b"free");
        }
        child += size(&data, child);
    }
    data
}

/// A file's H.264 and AAC publish as they are, B-frames included, and the slots end with the file.
///
/// A file without video publishes its audio alone, and its video slot shows
/// why.
#[cfg(feature = "file")]
#[tokio::test(start_paused = true)]
async fn a_file_passes_through() {
    let clips = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../moq-ext-sources/src/source/test_data");
    let clip = std::fs::read(clips.join("clip.mp4")).expect("the clip reads");
    let audio_only = std::env::temp_dir().join(format!(
        "moq-ext-publisher-audio-only-{}.mp4",
        std::process::id()
    ));
    std::fs::write(&audio_only, without_video(clip)).expect("the temp dir is writable");
    for path in [
        clips.join("clip.mp4"),
        clips.join("bframes.mp4"),
        audio_only.clone(),
    ] {
        let name = path.display();
        let file = moq_ext_sources::MediaFile::open(&path)
            .await
            .expect("the clip opens");
        let has_video = file.info().video.is_some();
        let has_audio = file.info().audio.is_some();
        if path == audio_only {
            assert!(!has_video && has_audio, "{name} still has its video");
        }
        let broadcast = LocalBroadcast::new();
        let options = moq_ext_sources::spec::OpenOptions::default().with_file(file);
        let spec = MediaSpec::file(&path, moq_ext_sources::FileEnd::Stop).with_options(options);
        broadcast.set_media(spec).await.expect("H.264 or AAC");
        // The catalog lists the renditions while they play, described by the file's records.
        let catalog = || {
            broadcast
                .shared
                .catalog
                .lock()
                .expect("poisoned")
                .snapshot()
        };
        tokio::time::timeout(TIMEOUT, async {
            while (has_video && catalog().video.renditions.is_empty())
                || (has_audio && catalog().audio.renditions.is_empty())
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{name} published no rendition"));
        let ended = |has: bool, state: &SlotState| {
            if has {
                *state == SlotState::Ended
            } else {
                matches!(state, SlotState::Failed(_))
            }
        };
        let mut status = broadcast.status();
        tokio::time::timeout(
            TIMEOUT,
            status.wait_for(|status| {
                ended(has_video, &status.video) && ended(has_audio, &status.audio)
            }),
        )
        .await
        .unwrap_or_else(|_| panic!("{name} did not end: {:?}", broadcast.status().borrow()))
        .expect("the broadcast is alive");
        if has_audio {
            let frames = broadcast.stats().audio.expect("audio stats").frames;
            assert!(frames > 10, "{name}: {frames} audio frames");
        }
    }
    std::fs::remove_file(&audio_only).expect("the file was written");
}

/// Two pre-encoded streams that agree on their frames' instants keep their offset on the broadcast clock.
///
/// The audio's first frame arrives later than the video's, and presents 64 ms
/// after it, as the audio of a file with an encoder delay does.
#[tokio::test]
async fn pre_encoded_streams_stay_aligned() {
    let clock = moq_mux::Clock::new();
    let start = std::time::Instant::now();
    let frame = |millis: u64| {
        moq_ext_sources::EncodedFrame::new(
            bytes::Bytes::new(),
            moq_net::Timestamp::from_micros(millis * 1000).unwrap(),
            start + Duration::from_millis(millis),
        )
    };
    let (mut video, mut audio) = (None, None);
    let video_at = super::wall_map(&mut video, &clock, &frame(0));
    std::thread::sleep(Duration::from_millis(30));
    let audio_at = super::wall_map(&mut audio, &clock, &frame(64));
    let apart = super::micros(audio_at) as i128 - super::micros(video_at) as i128;
    assert!((apart - 64_000).abs() < 1_000, "{apart} us apart");
}

/// `set_media` opens a spec's sources and sets them, and a source that fails leaves the broadcast alone.
///
/// A generated video with a tone encodes both. A spec of one medium leaves
/// the other as it is. A file goes out as it is stored with its own audio,
/// and a video encoding alone decodes both of its tracks.
#[cfg(feature = "file")]
#[tokio::test]
async fn a_spec_publishes_its_sources() {
    use moq_ext_sources::spec::{AudioSourceSpec, OpenOptions, TestTone};

    let clip = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../moq-ext-sources/src/source/test_data/clip.mp4");
    let options = OpenOptions::default().with_size(moq_video::Size::new(64, 48));
    let broadcast = LocalBroadcast::new();

    let pattern = MediaSpec::from(test_spec("test:bounce"))
        .with_audio(AudioSourceSpec::Test(TestTone::Beeps))
        .with_video_encoding(VideoEncoding::single(VideoRendition::p360()))
        .with_options(options);
    broadcast
        .set_media(pattern)
        .await
        .expect("the pattern and the beeps open");
    assert!(broadcast.video_source().is_some() && broadcast.audio_source().is_some());

    let missing = AudioSourceSpec::File {
        path: "missing.mp4".into(),
        looping: false,
    };
    broadcast
        .set_media(missing)
        .await
        .expect_err("the file does not open");
    assert_eq!(
        broadcast.audio_source().expect("the beeps").label(),
        "test-pattern",
        "a failed spec replaced the audio"
    );

    broadcast
        .set_media(test_spec("test:gradient"))
        .await
        .expect("the gradient opens");
    assert!(broadcast.audio_source().is_some(), "the beeps were dropped");
    broadcast
        .set_media(AudioSourceSpec::Test(TestTone::Tone))
        .await
        .expect("the tone opens");
    assert!(
        broadcast.video_source().is_some(),
        "the gradient was dropped"
    );

    let file = MediaSpec::file(&clip, moq_ext_sources::FileEnd::Stop);
    broadcast
        .set_media(file.clone())
        .await
        .expect("the clip passes through");
    assert!(broadcast.video_source().is_none() && broadcast.audio_source().is_none());
    let mut status = broadcast.status();
    tokio::time::timeout(
        TIMEOUT,
        status.wait_for(|status| status.video != SlotState::Off && status.audio != SlotState::Off),
    )
    .await
    .expect("the file's video and audio publish")
    .expect("the broadcast is alive");

    let decoded = file.with_video_encoding(VideoEncoding::single(VideoRendition::p360()));
    broadcast
        .set_media(decoded)
        .await
        .expect("the clip decodes");
    assert!(
        broadcast.video_source().is_some(),
        "the video passed through"
    );
    assert!(
        broadcast.audio_source().is_some(),
        "the audio passed through"
    );
    // Stops the decoder before the process exits, where a hardware
    // decoder still running at exit crashes the test binary.
    broadcast.close();
    tokio::time::timeout(TIMEOUT, broadcast.closed())
        .await
        .expect("the broadcast finishes");
}

/// Returns the video specifier `spec`.
fn test_spec(spec: &str) -> moq_ext_sources::spec::VideoSourceSpec {
    spec.parse().expect("a valid specifier")
}

/// Returns the names of the renditions `broadcast` reports.
fn renditions(broadcast: &LocalBroadcast) -> Vec<String> {
    broadcast
        .status()
        .borrow()
        .renditions
        .keys()
        .cloned()
        .collect()
}

/// A video switch through a spec keeps the renditions an earlier call gave, across a clear too.
#[tokio::test]
async fn a_switch_keeps_the_video_encoding() {
    let broadcast = LocalBroadcast::new();
    let small = VideoRendition::new("small").with_size(moq_video::Size::new(32, 24));
    let spec = MediaSpec::from(test_spec("test:bounce"))
        .with_video_encoding(VideoEncoding::single(small))
        .with_options(
            moq_ext_sources::spec::OpenOptions::default().with_size(moq_video::Size::new(64, 48)),
        );
    broadcast.set_media(spec).await.expect("the pattern opens");
    broadcast
        .set_media(test_spec("test:gradient"))
        .await
        .expect("the gradient opens");
    assert_eq!(
        renditions(&broadcast),
        ["small"],
        "the switch lost the ladder"
    );

    broadcast.clear_video();
    broadcast
        .set_media(test_spec("test"))
        .await
        .expect("the pattern opens");
    assert_eq!(
        renditions(&broadcast),
        ["small"],
        "the clear lost the ladder"
    );
}

/// An encoding without a source encodes the current source again.
#[tokio::test]
async fn an_encoding_alone_encodes_the_current_source_again() {
    let broadcast = LocalBroadcast::new();
    broadcast
        .set_media(test_spec("test"))
        .await
        .expect("the pattern opens");
    assert_eq!(renditions(&broadcast), ["video"]);
    let spec =
        MediaSpec::default().with_video_encoding(VideoEncoding::single(VideoRendition::p360()));
    broadcast.set_media(spec).await.expect("a valid encoding");
    assert_eq!(renditions(&broadcast), ["360p"]);
    assert_eq!(
        broadcast.video_source().expect("the pattern").label(),
        "test-pattern",
        "the source changed"
    );
}

/// An encoding alone does not overtake a call still opening its source, which then uses the encoding.
#[tokio::test]
async fn an_encoding_alone_leaves_a_pending_call_its_slot() {
    let broadcast = LocalBroadcast::new();
    broadcast
        .set_media(test_spec("test"))
        .await
        .expect("the pattern opens");
    let pending = MediaSpec::from(test_spec("test:gradient")).with_options(
        moq_ext_sources::spec::OpenOptions::default().with_size(moq_video::Size::new(32, 24)),
    );
    let claims = broadcast.claim(&pending);
    let ladder =
        MediaSpec::default().with_video_encoding(VideoEncoding::single(VideoRendition::p360()));
    broadcast.set_media(ladder).await.expect("a valid encoding");
    assert_eq!(renditions(&broadcast), ["360p"]);
    broadcast
        .set_claimed(pending, claims)
        .await
        .expect("the gradient opens");
    let video = broadcast.video_source().expect("the gradient");
    assert_eq!(
        video.format().size,
        moq_video::Size::new(32, 24),
        "the encoding overtook the pending call"
    );
    assert_eq!(
        renditions(&broadcast),
        ["360p"],
        "the call lost the encoding"
    );
}

/// A call that a later change of its slot overtook drops what it opened.
///
/// The first call claims the video, the second sets it, and the first then
/// finishes its open and leaves the second's video in place. The audio it
/// named, which no later call changed, still goes out.
#[tokio::test]
async fn the_last_call_wins() {
    let broadcast = LocalBroadcast::new();
    let sized = |width, height| {
        moq_ext_sources::spec::OpenOptions::default().with_size(moq_video::Size::new(width, height))
    };
    let first = MediaSpec::test().with_options(sized(64, 48));
    let claims = broadcast.claim(&first);
    let second = MediaSpec::from(test_spec("test:gradient")).with_options(sized(32, 24));
    broadcast
        .set_media(second)
        .await
        .expect("the gradient opens");
    broadcast
        .set_claimed(first, claims)
        .await
        .expect("the overtaken call opens its sources");
    let video = broadcast.video_source().expect("the gradient");
    assert_eq!(video.format().size, moq_video::Size::new(32, 24));
    assert!(
        broadcast.audio_source().is_some(),
        "the beeps did not go out"
    );
}

/// A call without options opens with the options of the last call that gave any.
///
/// An overtaken call's options lose too, as its video does.
#[tokio::test]
async fn a_switch_keeps_the_open_options() {
    let broadcast = LocalBroadcast::new();
    let sized = |width, height| {
        moq_ext_sources::spec::OpenOptions::default().with_size(moq_video::Size::new(width, height))
    };
    let first = MediaSpec::from(test_spec("test")).with_options(sized(64, 48));
    let claims = broadcast.claim(&first);
    let second = MediaSpec::from(test_spec("test:gradient")).with_options(sized(32, 24));
    broadcast
        .set_media(second)
        .await
        .expect("the gradient opens");
    broadcast
        .set_claimed(first, claims)
        .await
        .expect("the overtaken call opens its source");
    broadcast
        .set_media(test_spec("test:bounce"))
        .await
        .expect("the pattern opens");
    let video = broadcast.video_source().expect("the pattern");
    assert_eq!(
        video.format().size,
        moq_video::Size::new(32, 24),
        "the switch did not open with the kept options"
    );
}

/// A file that does not open fails, and changes neither slot.
#[cfg(feature = "file")]
#[tokio::test]
async fn a_file_that_does_not_open_changes_nothing() {
    let broadcast = LocalBroadcast::new();
    let file = MediaSpec::file("missing.mp4", moq_ext_sources::FileEnd::Stop);
    broadcast
        .set_media(file)
        .await
        .expect_err("the file does not open");
    assert_eq!(broadcast.status().borrow().video, SlotState::Off);
    assert_eq!(broadcast.status().borrow().audio, SlotState::Off);
}

/// The presets name the specifiers their docs give.
#[test]
fn the_presets_are_their_specifiers() {
    let test = MediaSpec::test();
    assert_eq!(test.video, Some(test_spec("test")));
    assert_eq!(test.audio, Some("test".parse().expect("a spec")));
    assert!(test.video_encoding.is_none() && test.audio_encoding.is_none());
    #[cfg(feature = "capture")]
    {
        let camera = MediaSpec::camera();
        assert_eq!(camera.video, Some(test_spec("cam")));
        assert_eq!(camera.audio, Some("mic".parse().expect("a spec")));
        let screen = MediaSpec::screen();
        assert_eq!(screen.video, Some(test_spec("screen")));
        assert_eq!(screen.audio, None, "the screen preset replaced the audio");
    }
    #[cfg(feature = "file")]
    {
        let file = MediaSpec::file("talk.mp4", moq_ext_sources::FileEnd::Restart);
        assert_eq!(file.video, Some(test_spec("file:talk.mp4:loop")));
        assert_eq!(
            file.audio,
            Some("file:talk.mp4:loop".parse().expect("a spec"))
        );
    }
}

/// A setter called while a `set_media` call opens its sources wins over that call.
#[tokio::test]
async fn a_setter_overtakes_a_claimed_call() {
    let broadcast = LocalBroadcast::new();
    let first = MediaSpec::from(test_spec("test")).with_options(
        moq_ext_sources::spec::OpenOptions::default().with_size(moq_video::Size::new(64, 48)),
    );
    let claims = broadcast.claim(&first);
    let pattern = VideoSource::test_pattern(
        moq_video::Size::new(32, 24),
        moq_video::FrameRate::new(30, 1).expect("a valid rate"),
    )
    .expect("the pattern thread starts");
    broadcast
        .set_video(pattern, VideoEncoding::default())
        .expect("a valid encoding");
    broadcast
        .set_claimed(first, claims)
        .await
        .expect("the overtaken call opens its source");
    let video = broadcast.video_source().expect("the pattern");
    assert_eq!(video.format().size, moq_video::Size::new(32, 24));
}

/// A later call that fails still overtakes an earlier one, so neither changes the slot.
#[tokio::test]
async fn a_failed_later_call_overtakes_an_earlier_one() {
    let broadcast = LocalBroadcast::new();
    let first = MediaSpec::from(test_spec("test")).with_options(
        moq_ext_sources::spec::OpenOptions::default().with_size(moq_video::Size::new(64, 48)),
    );
    let claims = broadcast.claim(&first);
    let empty =
        MediaSpec::from(test_spec("test:gradient")).with_video_encoding(VideoEncoding::ladder([]));
    broadcast
        .set_media(empty)
        .await
        .expect_err("an empty ladder is refused");
    broadcast
        .set_claimed(first, claims)
        .await
        .expect("the overtaken call opens its source");
    assert!(
        broadcast.video_source().is_none(),
        "the earlier call set its video"
    );
}

/// An audio switch through a spec keeps the audio encoding an earlier call gave.
#[tokio::test]
async fn a_switch_keeps_the_audio_encoding() {
    let broadcast = LocalBroadcast::new();
    let format = moq_ext_sources::AudioFormat {
        sample_rate: 48_000,
        layout: moq_audio::Layout::Stereo,
    };
    let beeps = MediaSpec::from(moq_ext_sources::spec::AudioSourceSpec::Test(
        moq_ext_sources::spec::TestTone::Beeps,
    ))
    .with_audio_encoding(AudioEncoding::pcm(format));
    broadcast.set_media(beeps).await.expect("the beeps open");
    assert_eq!(renditions(&broadcast), ["pcm"]);
    broadcast
        .set_media(moq_ext_sources::spec::AudioSourceSpec::Test(
            moq_ext_sources::spec::TestTone::Tone,
        ))
        .await
        .expect("the tone opens");
    assert_eq!(
        renditions(&broadcast),
        ["pcm"],
        "the switch lost the encoding"
    );
}

/// A muted source goes on encoding, so the track keeps its timeline.
#[tokio::test]
async fn a_muted_source_goes_on_encoding() {
    let broadcast = LocalBroadcast::new();
    let tone = AudioSource::tone(440.0, moq_audio::Layout::Mono).expect("the tone thread starts");
    broadcast
        .set_audio(tone, AudioEncoding::voice())
        .expect("a valid encoding");
    audio_becomes(&broadcast, SlotState::Running).await;
    broadcast.set_audio_muted(true);
    let frames = || broadcast.stats().audio.map_or(0, |audio| audio.frames);
    let muted_at = frames();
    tokio::time::timeout(TIMEOUT, async {
        while frames() <= muted_at + 5 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the muted tone stopped encoding");
    assert_eq!(broadcast.status().borrow().audio, SlotState::Running);
}
