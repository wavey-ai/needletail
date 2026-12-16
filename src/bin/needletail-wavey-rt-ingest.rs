//! Standalone Needletail `wavey-rt` contributor ingest daemon.
//!
//! Accepts 1-RTT `wavey-rt` contributors (`wavey_rt::Sender`), reassembles 4K
//! video and studio audio objects, optionally forwards them to a downstream
//! UDP target, and prints periodic JSON telemetry snapshots.

use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use clap::{Parser, ValueEnum};
use needletail::wavey_rt_ingest::{
    FrameSink, WaveyRtIngestOptions, WaveyRtIngestServer, WaveyRtLaneName,
};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum LaneArg {
    BroadcastIngest,
    Video4k,
    AudioOpus1ms,
    AudioOpus2_5ms,
    AudioPcm24,
}

impl From<LaneArg> for WaveyRtLaneName {
    fn from(value: LaneArg) -> Self {
        match value {
            LaneArg::BroadcastIngest => Self::BroadcastIngest,
            LaneArg::Video4k => Self::Video4k,
            LaneArg::AudioOpus1ms => Self::AudioOpus1ms,
            LaneArg::AudioOpus2_5ms => Self::AudioOpus2_5ms,
            LaneArg::AudioPcm24 => Self::AudioPcm24,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "needletail-wavey-rt-ingest",
    about = "Accept wavey-rt contributors into Needletail"
)]
struct Args {
    /// Local UDP address to bind for incoming wavey-rt contributors.
    #[arg(long, env = "NEEDLETAIL_WAVEY_RT_LISTEN", default_value = "0.0.0.0:24000")]
    listen: SocketAddr,

    /// Transport lane profile.
    #[arg(long, value_enum, default_value_t = LaneArg::BroadcastIngest)]
    lane: LaneArg,

    /// Recovery or playout budget in milliseconds.
    #[arg(long, default_value_t = 60)]
    latency_ms: u64,

    /// Optional pacing ceiling in bits per second.
    #[arg(long)]
    max_bitrate_bps: Option<u64>,

    /// Optional downstream UDP address to forward reassembled frame payloads.
    #[arg(long)]
    forward_udp: Option<SocketAddr>,

    /// Telemetry JSON reporting interval in seconds (0 disables periodic logs).
    #[arg(long, default_value_t = 5)]
    stats_interval_secs: u64,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    let forward_sock = match args.forward_udp {
        Some(target) => {
            let sock = UdpSocket::bind("0.0.0.0:0")?;
            sock.connect(target)?;
            Some(Arc::new(sock))
        }
        None => None,
    };

    let sink: FrameSink = Arc::new(move |_cid, obj| {
        if let Some(sock) = &forward_sock {
            for chunk in obj.payload.chunks(1316) {
                let _ = sock.send(chunk);
            }
        }
    });

    let server = WaveyRtIngestServer::start(
        &WaveyRtIngestOptions {
            listen_addr: args.listen,
            lane: args.lane.into(),
            latency_ms: args.latency_ms,
            max_bitrate_bps: args.max_bitrate_bps,
            reuse_port: false,
        },
        sink,
    )?;

    eprintln!(
        "needletail-wavey-rt-ingest listening on {} (lane={}, latency_ms={})",
        server.local_addr(),
        WaveyRtLaneName::from(args.lane).cli_name(),
        args.latency_ms
    );

    let mut ticker = if args.stats_interval_secs > 0 {
        Some(tokio::time::interval(Duration::from_secs(
            args.stats_interval_secs,
        )))
    } else {
        None
    };

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                eprintln!("shutting down needletail-wavey-rt-ingest");
                break;
            }
            _ = async {
                match &mut ticker {
                    Some(t) => { t.tick().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {
                let snap = server.snapshot();
                if let Ok(line) = serde_json::to_string(&snap) {
                    println!("{line}");
                }
            }
        }
    }

    server.stop();
    Ok(())
}
