//! Native `wavey-rt` contributor ingest server for Needletail.
//!
//! Accepts `wavey-rt` 1-RTT contributor connections (`wavey_rt::Sender`),
//! reassembles complete 4K video and studio audio objects via
//! `wavey_rt::FrameReassembler`, forwards them to a downstream Needletail
//! handler or UDP sink, and publishes live atomic telemetry for operations
//! collectors and Mission Control.

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use wavey_rt::{ClientConfig, Listener, MediaLane, Priority, ReassembledObject};

/// Configuration for a Needletail `wavey-rt` contributor ingress listener.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaveyRtIngestOptions {
    pub listen_addr: SocketAddr,
    pub lane: WaveyRtLaneName,
    pub latency_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bitrate_bps: Option<u64>,
    #[serde(default)]
    pub reuse_port: bool,
}

/// Serializable `wavey-rt` lane selector shared by service plans and ingest CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaveyRtLaneName {
    BroadcastIngest,
    Video4k,
    AudioOpus1ms,
    AudioOpus2_5ms,
    AudioPcm24,
}

impl WaveyRtLaneName {
    #[must_use]
    pub const fn to_media_lane(self) -> MediaLane {
        match self {
            Self::BroadcastIngest => MediaLane::BroadcastIngest,
            Self::Video4k => MediaLane::Video4k,
            Self::AudioOpus1ms => MediaLane::AudioOpus1ms,
            Self::AudioOpus2_5ms => MediaLane::AudioOpus2_5ms,
            Self::AudioPcm24 => MediaLane::AudioPcm24,
        }
    }

    #[must_use]
    pub const fn cli_name(self) -> &'static str {
        match self {
            Self::BroadcastIngest => "broadcast-ingest",
            Self::Video4k => "video-4k",
            Self::AudioOpus1ms => "audio-opus-1ms",
            Self::AudioOpus2_5ms => "audio-opus-2-5ms",
            Self::AudioPcm24 => "audio-pcm-24",
        }
    }
}

/// JSON-serializable telemetry snapshot of a `wavey-rt` contributor ingress.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestSnapshot {
    pub contributors_accepted: u64,
    pub contributors_active: u64,
    pub frames_received: u64,
    pub keyframes_received: u64,
    pub audio_frames_received: u64,
    pub bytes_received: u64,
    pub fec_healed_fragments: u64,
    pub rexmit_fragments: u64,
}

#[derive(Default)]
struct IngestCounters {
    contributors_accepted: AtomicU64,
    contributors_active: AtomicU64,
    frames_received: AtomicU64,
    keyframes_received: AtomicU64,
    audio_frames_received: AtomicU64,
    bytes_received: AtomicU64,
    fec_healed_fragments: AtomicU64,
    rexmit_fragments: AtomicU64,
}

impl IngestCounters {
    fn snapshot(&self) -> IngestSnapshot {
        IngestSnapshot {
            contributors_accepted: self.contributors_accepted.load(Ordering::Relaxed),
            contributors_active: self.contributors_active.load(Ordering::Relaxed),
            frames_received: self.frames_received.load(Ordering::Relaxed),
            keyframes_received: self.keyframes_received.load(Ordering::Relaxed),
            audio_frames_received: self.audio_frames_received.load(Ordering::Relaxed),
            bytes_received: self.bytes_received.load(Ordering::Relaxed),
            fec_healed_fragments: self.fec_healed_fragments.load(Ordering::Relaxed),
            rexmit_fragments: self.rexmit_fragments.load(Ordering::Relaxed),
        }
    }

    fn record_frame(&self, obj: &ReassembledObject) {
        self.frames_received.fetch_add(1, Ordering::Relaxed);
        self.bytes_received
            .fetch_add(obj.payload.len() as u64, Ordering::Relaxed);
        self.fec_healed_fragments
            .fetch_add(u64::from(obj.fec_healed_frags), Ordering::Relaxed);
        self.rexmit_fragments
            .fetch_add(u64::from(obj.rexmit_frags), Ordering::Relaxed);
        match obj.priority {
            Priority::Idr => {
                self.keyframes_received.fetch_add(1, Ordering::Relaxed);
            }
            Priority::Audio => {
                self.audio_frames_received.fetch_add(1, Ordering::Relaxed);
            }
            Priority::Ref | Priority::NonRef => {}
        }
    }
}

/// Callback invoked for each reassembled media object arriving from a contributor.
pub type FrameSink = Arc<dyn Fn(u32, ReassembledObject) + Send + Sync + 'static>;

/// Running Needletail `wavey-rt` contributor ingest server.
pub struct WaveyRtIngestServer {
    local_addr: SocketAddr,
    counters: Arc<IngestCounters>,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl WaveyRtIngestServer {
    /// Binds a `wavey-rt` listener and spawns an accept loop that dispatches
    /// every incoming contributor's reassembled frames into `sink`.
    pub fn start(opts: &WaveyRtIngestOptions, sink: FrameSink) -> io::Result<Self> {
        let mut cfg = ClientConfig::for_lane(opts.lane.to_media_lane(), opts.latency_ms)
            .with_reuse_port(opts.reuse_port);
        if let Some(bps) = opts.max_bitrate_bps {
            cfg = cfg.with_max_bitrate_bps(bps);
        }
        let listener = Listener::bind(opts.listen_addr, cfg)?;
        let local_addr = listener.local_addr();
        let counters = Arc::new(IngestCounters::default());
        let stop = Arc::new(AtomicBool::new(false));

        let t_counters = Arc::clone(&counters);
        let t_stop = Arc::clone(&stop);

        let accept_thread = thread::Builder::new()
            .name(format!("needletail-wavey-rt-accept-{}", local_addr.port()))
            .spawn(move || {
                let mut workers: Vec<JoinHandle<()>> = Vec::new();
                while !t_stop.load(Ordering::Acquire) {
                    match listener.accept_timeout(Duration::from_millis(50)) {
                        Ok(Some(receiver)) => {
                            let cid = receiver.conn_id();
                            t_counters
                                .contributors_accepted
                                .fetch_add(1, Ordering::Relaxed);
                            t_counters
                                .contributors_active
                                .fetch_add(1, Ordering::Relaxed);
                            let w_counters = Arc::clone(&t_counters);
                            let w_stop = Arc::clone(&t_stop);
                            let w_sink = Arc::clone(&sink);
                            if let Ok(handle) = thread::Builder::new()
                                .name(format!("needletail-wavey-rt-contrib-{cid}"))
                                .spawn(move || {
                                    while !w_stop.load(Ordering::Acquire) {
                                        match receiver.recv_frame_timeout(Duration::from_millis(50))
                                        {
                                            Ok(Some(obj)) => {
                                                w_counters.record_frame(&obj);
                                                w_sink(cid, obj);
                                            }
                                            Ok(None) => {}
                                            Err(_) => break,
                                        }
                                    }
                                    w_counters
                                        .contributors_active
                                        .fetch_sub(1, Ordering::Relaxed);
                                })
                            {
                                workers.push(handle);
                            }
                        }
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
                listener.close();
                for w in workers {
                    let _ = w.join();
                }
            })?;

        Ok(Self {
            local_addr,
            counters,
            stop,
            accept_thread: Some(accept_thread),
        })
    }

    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    #[must_use]
    pub fn snapshot(&self) -> IngestSnapshot {
        self.counters.snapshot()
    }

    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for WaveyRtIngestServer {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use wavey_rt::{ClientConfig, MediaLane, Sender};

    #[test]
    fn accepts_wavey_rt_sdk_contributors_and_tracks_metrics() {
        let received: Arc<Mutex<Vec<(u32, u32, Priority, Vec<u8>)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let sink_buf = Arc::clone(&received);
        let sink: FrameSink = Arc::new(move |cid, obj| {
            sink_buf
                .lock()
                .unwrap()
                .push((cid, obj.frame_id, obj.priority, obj.payload));
        });

        let server = WaveyRtIngestServer::start(
            &WaveyRtIngestOptions {
                listen_addr: "127.0.0.1:0".parse().unwrap(),
                lane: WaveyRtLaneName::Video4k,
                latency_ms: 40,
                max_bitrate_bps: None,
                reuse_port: false,
            },
            sink,
        )
        .expect("start wavey-rt ingest server");

        let video_contrib = Sender::connect(
            server.local_addr(),
            ClientConfig::for_lane(MediaLane::Video4k, 40),
        )
        .expect("connect video contributor");
        let audio_contrib = Sender::connect(
            server.local_addr(),
            ClientConfig::for_lane(MediaLane::AudioOpus1ms, 20),
        )
        .expect("connect audio contributor");

        let keyframe = vec![0x47u8; 36_000];
        let pframe = vec![0x22u8; 12_000];
        let audio = vec![0xAAu8; 240];

        video_contrib.send_keyframe(keyframe.clone()).unwrap();
        video_contrib.send_video(pframe.clone(), false).unwrap();
        audio_contrib.send_audio(audio.clone()).unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while received.lock().unwrap().len() < 3 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }

        let snap = server.snapshot();
        assert_eq!(snap.contributors_accepted, 2);
        assert_eq!(snap.frames_received, 3);
        assert_eq!(snap.keyframes_received, 1);
        assert_eq!(snap.audio_frames_received, 1);
        assert_eq!(
            snap.bytes_received,
            (keyframe.len() + pframe.len() + audio.len()) as u64
        );

        video_contrib.close();
        audio_contrib.close();
        server.stop();
    }
}
