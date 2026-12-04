# NETINT Quadra rendition contributor (SRT & RIST)

This directory is the host-side contract for running a Linode NETINT Quadra VPU
instance (`g1-accelerated-netint-vpu-*`) as a Needletail adaptive-rendition
contributor over **SRT**, **RIST**, or **both**.

## Supported topologies

1. **Inline VPU contributor (`NEEDLETAIL_QUADRA_DERIVED_ONLY=0`, single broadcaster push):**
   A broadcaster (OBS, FFmpeg, hardware encoder) sends **one** SRT or RIST
   MPEG-TS feed directly to the Quadra Linode. `av-contrib` publishes the
   passthrough source stream (`1`) and hardware-transcoded derived renditions
   (`101`, `102`, `103`) into `av-mesh` under synchronized session epochs.
2. **Derived-only VPU worker (`NEEDLETAIL_QUADRA_DERIVED_ONLY=1`, isolated failure domain):**
   A primary contributor owns stream `1`. The source (or an internal mirror)
   sends a second SRT or RIST feed to the Quadra host on internal stream `9001`;
   the Quadra host publishes only streams `101`, `102`, and `103`.

Both modes support live H.264 SPS dimension probing (`NEEDLETAIL_QUADRA_AUTO_PROBE=1`),
B-frame-safe PTS matching, clean decoder/encoder flush on SRT/RIST reconnect,
optional H.265/HEVC rungs (`...:h265`), and live telemetry at `/api/status`
(`transcoder` object).

## Build

Build `av-contrib` on Linux with both SRT ingest and the NETINT Quadra backend:

```sh
NEEDLETAIL_ENABLE_SRT=1 \
NEEDLETAIL_ENABLE_QUADRA=1 \
  scripts/multicloud-qualification/build-components.sh
```

Or build directly in `av-contrib`:

```sh
cargo build --release --bin av-contrib --features srt-ingest,quadra-renditions
```

For RIST-only builds without libsrt, omit `NEEDLETAIL_ENABLE_SRT=1` (pass
`--no-default-features --features quadra-renditions`). For dry-run testing
without VPU hardware, set `NEEDLETAIL_QUADRA_BACKEND=passthrough`.

The resulting `av-contrib` binary contains the vendored NETINT userspace
library; the Linode VPU host still needs the provider NETINT driver, firmware,
and `/dev/nvme*` + `/dev/netint` device nodes.

## Install on a Linode VPU host

Install:

- the Quadra-enabled binary as `/usr/local/bin/av-contrib`;
- `av-contrib-quadra-run` as `/usr/local/bin/needletail-av-contrib-quadra-run` (mode `0755`);
- `needletail-quadra-contrib.service` under `/etc/systemd/system/`;
- a private copy of `quadra.env.example` as `/etc/needletail/quadra.env` (mode `0600`);
- the Needletail TLS certificate and key under `/etc/needletail/tls/`.

The `needletail` user must be able to open `/dev/nvme*` and `/dev/netint` via
the provider udev rules (`SupplementaryGroups=disk` in the unit). Do not make
the device nodes world-writable.

## Sending test feeds (SRT and RIST)

**SRT (FFmpeg / OBS):**

```sh
ffmpeg -re -f lavfi -i testsrc2=size=1920x1080:rate=30 \
  -f lavfi -i sine=frequency=440:sample_rate=48000 \
  -c:v libx264 -preset veryfast -tune zerolatency -b:v 8M -g 60 -keyint_min 60 \
  -c:a aac -b:a 128k -f mpegts \
  "srt://<QUADRA_IP>:27001?mode=caller&latency=120000&pkt_size=1316"
```

Add `&passphrase=...&streamid=live/1` when `NEEDLETAIL_QUADRA_SRT_PASSPHRASE`
and `NEEDLETAIL_QUADRA_SRT_EXPECTED_STREAM_ID` are set.

**RIST (FFmpeg / `ristsender`):**

```sh
ffmpeg -re -f lavfi -i testsrc2=size=1920x1080:rate=30 \
  -f lavfi -i sine=frequency=440:sample_rate=48000 \
  -c:v libx264 -preset veryfast -tune zerolatency -b:v 8M -g 60 -keyint_min 60 \
  -c:a aac -b:a 128k -f mpegts \
  "rist://<QUADRA_IP>:27000?profile=main&buffer=1000"
```

## Adaptive HLS edge configuration

Set the following on every Needletail playback edge:

```text
NEEDLETAIL_HLS_RENDITIONS=1:1:25000000:20000000:3840x2160:25000;1:101:8000000:7000000:1920x1080:25000;1:102:4000000:3500000:1280x720:25000;1:103:2000000:1500000:854x480:25000
NEEDLETAIL_HLS_RENDITION_STALE_MS=5000
```

`/live/1/master.m3u8` lists only renditions that have both a current
initialization segment and media newer than the stale threshold.

## Qualification gates

Before promoting the ladder:

1. `/api/status` reports `transcoder.backend == "netint-quadra"`, `state == "active"`, and active rungs matching the live source dimensions;
2. SRT push (UDP 27001) and RIST push (UDP 27000) both publish matching audio and declared video dimensions on streams `101`, `102`, and `103`;
3. disconnecting and reconnecting SRT or RIST flushes cleanly (`sessions_finished` increments, `errors == 0`) and resumes ABR playback with fresh session epochs;
4. every edge serves a fresh adaptive `master.m3u8` and all active media playlists;
5. forced packet loss produces no MPEG-TS continuity errors;
6. in derived-only mode, stopping the Quadra service removes only the derived variants from `master.m3u8` within five seconds while stream `1` continues.
