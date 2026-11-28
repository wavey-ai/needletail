use std::{cell::RefCell, rc::Rc};

use futures::future::try_join_all;
use gloo_timers::future::TimeoutFuture;
use js_sys::{Array, Function, Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::{spawn_local, JsFuture};
use web_sys::{
    AbortController, AbortSignal, AudioContext, AudioContextOptions, GainNode, Request,
    RequestCache, RequestInit, Response, Url,
};

const POLL_MS: u32 = 50;
const MIN_START_PARTS: usize = 20;
const PART_BATCH_SIZE: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PcmProfile {
    pub channel_count: u32,
    pub sample_rate: u32,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct PcmTelemetry {
    pub muted: bool,
    pub paused: bool,
    pub received_parts: u64,
    pub missing_parts: u64,
    pub scheduled_ms: f64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PcmState {
    Ready,
    Buffering,
    Live,
    Paused,
    Error,
}

pub(crate) struct PcmStatus {
    pub state: PcmState,
    pub profile: Option<PcmProfile>,
    pub telemetry: PcmTelemetry,
    pub error: Option<JsValue>,
}

#[derive(Clone)]
pub(crate) struct PcmPlayer(Rc<RefCell<Playback>>);

struct Playback {
    playlist_url: String,
    base_url: String,
    target_buffer_ms: f64,
    on_status: Rc<dyn Fn(PcmStatus)>,
    abort: AbortController,
    profile: Option<PcmProfile>,
    context: Option<AudioContext>,
    gain: Option<GainNode>,
    next_sequence: Option<u64>,
    next_start_time: Option<f64>,
    pending_parts: Vec<Vec<Vec<f32>>>,
    running: bool,
    destroyed: bool,
    generation: u64,
    muted: bool,
    received_parts: u64,
    missing_parts: u64,
}

impl PcmPlayer {
    pub(crate) fn new(
        playlist_url: &str,
        target_buffer_ms: f64,
        on_status: impl Fn(PcmStatus) + 'static,
    ) -> Result<Self, JsValue> {
        let playlist_url = Url::new(playlist_url)?.href();
        let base_url = Url::new_with_base(".", &playlist_url)?.href();
        Ok(Self(Rc::new(RefCell::new(Playback {
            playlist_url,
            base_url,
            target_buffer_ms,
            on_status: Rc::new(on_status),
            abort: AbortController::new()?,
            profile: None,
            context: None,
            gain: None,
            next_sequence: None,
            next_start_time: None,
            pending_parts: Vec::new(),
            running: false,
            destroyed: false,
            generation: 0,
            muted: false,
            received_parts: 0,
            missing_parts: 0,
        }))))
    }

    pub(crate) async fn initialize(&self) -> Result<PcmProfile, JsValue> {
        let (url, signal) = {
            let playback = self.0.borrow();
            (
                Url::new_with_base("init.mp4", &playback.base_url)?.href(),
                playback.abort.signal(),
            )
        };
        let response = fetch(&url, &signal, "PCM initialization").await?;
        let profile = parse_pcm_init(&response_bytes(response).await?)?;
        {
            let mut playback = self.0.borrow_mut();
            if playback.destroyed {
                return Err(error("Player closed."));
            }
            let context = audio_context(profile.sample_rate)?;
            let gain = context.create_gain()?;
            gain.gain()
                .set_value(if playback.muted { 0.0 } else { 1.0 });
            gain.connect_with_audio_node(&context.destination())?;
            playback.profile = Some(profile);
            playback.context = Some(context);
            playback.gain = Some(gain);
        }
        self.report(PcmState::Ready, None);
        let player = self.clone();
        spawn_local(async move {
            if let Err(err) = player.receive().await {
                player.report(PcmState::Error, Some(err));
            }
        });
        Ok(profile)
    }

    pub(crate) fn telemetry(&self) -> PcmTelemetry {
        self.0.borrow().telemetry()
    }

    pub(crate) async fn resume(&self) -> Result<(), JsValue> {
        let (context, generation) = {
            let mut playback = self.0.borrow_mut();
            let context = playback
                .context
                .clone()
                .ok_or_else(|| error("The PCM player is not ready."))?;
            playback.reset_queue();
            (context, playback.generation)
        };
        JsFuture::from(context.resume()?).await?;
        {
            let mut playback = self.0.borrow_mut();
            if playback.generation != generation || playback.destroyed {
                return Ok(());
            }
            playback.running = true;
        }
        self.report(PcmState::Buffering, None);
        Ok(())
    }

    pub(crate) async fn pause(&self) -> Result<(), JsValue> {
        let (context, generation) = {
            let mut playback = self.0.borrow_mut();
            playback.running = false;
            playback.reset_queue();
            (playback.context.clone(), playback.generation)
        };
        if let Some(context) = context {
            JsFuture::from(context.suspend()?).await?;
        }
        if self.0.borrow().generation == generation {
            self.report(PcmState::Paused, None);
        }
        Ok(())
    }

    pub(crate) async fn jump_to_live(&self) -> Result<(), JsValue> {
        let was_running = self.0.borrow().running;
        self.pause().await?;
        if was_running {
            self.resume().await?;
        }
        Ok(())
    }

    pub(crate) fn set_muted(&self, muted: bool) {
        let state = {
            let mut playback = self.0.borrow_mut();
            playback.muted = muted;
            if let Some(gain) = &playback.gain {
                gain.gain().set_value(if muted { 0.0 } else { 1.0 });
            }
            if playback.running {
                PcmState::Live
            } else {
                PcmState::Ready
            }
        };
        self.report(state, None);
    }

    pub(crate) fn set_target_buffer_ms(&self, milliseconds: f64) {
        self.0.borrow_mut().target_buffer_ms = if milliseconds.is_nan() || milliseconds == 0.0 {
            150.0
        } else {
            milliseconds.clamp(100.0, 5_000.0)
        };
    }

    pub(crate) fn destroy(&self) {
        let mut playback = self.0.borrow_mut();
        playback.destroyed = true;
        playback.running = false;
        playback.reset_queue();
        playback.abort.abort();
        if let Some(context) = playback.context.take() {
            if let Ok(closed) = context.close() {
                spawn_local(async move {
                    let _ = JsFuture::from(closed).await;
                });
            }
        }
    }

    fn report(&self, state: PcmState, error: Option<JsValue>) {
        let playback = self.0.borrow();
        let generation = playback.generation;
        let status = PcmStatus {
            state,
            profile: playback.profile,
            telemetry: playback.telemetry(),
            error,
        };
        let weak = Rc::downgrade(&self.0);
        spawn_local(async move {
            if let Some(playback) = weak.upgrade() {
                let callback = {
                    let playback = playback.borrow();
                    (!playback.destroyed && playback.generation == generation)
                        .then(|| playback.on_status.clone())
                };
                if let Some(callback) = callback {
                    callback(status);
                }
            }
        });
    }

    async fn receive(&self) -> Result<(), JsValue> {
        loop {
            let (running, url, signal, generation) = {
                let playback = self.0.borrow();
                if playback.destroyed {
                    return Ok(());
                }
                (
                    playback.running,
                    playback.playlist_url.clone(),
                    playback.abort.signal(),
                    playback.generation,
                )
            };
            if running {
                let result = async {
                    let response = fetch(&url, &signal, "PCM playlist").await?;
                    let text = JsFuture::from(response.text()?)
                        .await?
                        .as_string()
                        .unwrap_or_default();
                    self.consume_parts(&parse_parts(&text), generation).await
                }
                .await;
                if self.0.borrow().generation != generation || !result? {
                    continue;
                }
            }
            TimeoutFuture::new(POLL_MS).await;
        }
    }

    async fn consume_parts(&self, parts: &[Part<'_>], generation: u64) -> Result<bool, JsValue> {
        let Some((first, last)) = parts.first().zip(parts.last()) else {
            return Ok(true);
        };
        let (available, base_url, signal, channel_count) = {
            let mut playback = self.0.borrow_mut();
            if playback.generation != generation {
                return Ok(true);
            }
            let target_parts =
                (playback.target_buffer_ms / (last.duration * 1_000.0).max(1.0)).ceil() as usize;
            let start_part = parts
                .len()
                .saturating_sub(target_parts.max(MIN_START_PARTS));
            let mut next = playback.next_sequence.unwrap_or(parts[start_part].sequence);
            if next < first.sequence {
                next = first.sequence;
                playback.next_start_time = None;
                playback.pending_parts.clear();
            }
            playback.next_sequence = Some(next);
            (
                parts
                    .iter()
                    .filter(move |part| part.sequence >= next)
                    .take(PART_BATCH_SIZE),
                playback.base_url.clone(),
                playback.abort.signal(),
                playback
                    .profile
                    .expect("initialized PCM profile")
                    .channel_count as usize,
            )
        };
        let results = try_join_all(available.map(|part| {
            let base_url = &base_url;
            let signal = &signal;
            async move {
                let url = Url::new_with_base(part.uri, base_url)?.href();
                let what = format!("PCM part {}", part.sequence);
                let response = fetch(&url, signal, &what).await?;
                let bytes = response_bytes(response).await?;
                Ok::<_, JsValue>((
                    part.sequence,
                    decode_pcm(extract_mdat(&bytes)?, channel_count)?,
                ))
            }
        }))
        .await?;
        if results.is_empty() {
            return Ok(true);
        }
        let (caught_up, scheduled) = {
            let mut playback = self.0.borrow_mut();
            if playback.generation != generation {
                return Ok(true);
            }
            let mut next = playback.next_sequence.expect("initialized PCM sequence");
            for (sequence, decoded) in results {
                playback.missing_parts += sequence.saturating_sub(next);
                next = sequence.saturating_add(1);
                playback.pending_parts.push(decoded);
                playback.received_parts += 1;
            }
            playback.next_sequence = Some(next);
            let scheduled = playback.pending_parts.len() >= MIN_START_PARTS;
            if scheduled {
                playback.schedule()?;
            }
            (next > last.sequence, scheduled)
        };
        if scheduled {
            self.report(PcmState::Live, None);
        }
        Ok(caught_up)
    }
}

impl Playback {
    fn telemetry(&self) -> PcmTelemetry {
        let scheduled_ms = self
            .context
            .as_ref()
            .zip(self.next_start_time)
            .map_or(0.0, |(context, time)| {
                ((time - context.current_time()) * 1_000.0).max(0.0)
            });
        PcmTelemetry {
            muted: self.muted,
            paused: !self.running,
            received_parts: self.received_parts,
            missing_parts: self.missing_parts,
            scheduled_ms,
        }
    }

    fn reset_queue(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.pending_parts.clear();
        self.next_sequence = None;
        self.next_start_time = None;
    }

    fn schedule(&mut self) -> Result<(), JsValue> {
        let profile = self.profile.expect("initialized PCM profile");
        let context = self.context.as_ref().expect("initialized PCM context");
        let gain = self.gain.as_ref().expect("initialized PCM gain");
        let frames = self
            .pending_parts
            .iter()
            .map(|part| part[0].len())
            .sum::<usize>();
        let buffer = context.create_buffer(
            profile.channel_count,
            frames as u32,
            profile.sample_rate as f32,
        )?;
        for channel in 0..profile.channel_count {
            let mut samples = Vec::with_capacity(frames);
            for part in &self.pending_parts {
                samples.extend_from_slice(&part[channel as usize]);
            }
            buffer.copy_to_channel(&samples, channel as i32)?;
        }
        let source = context.create_buffer_source()?;
        source.set_buffer(Some(&buffer));
        source.connect_with_audio_node(gain)?;
        let current = context.current_time();
        let start = match self.next_start_time {
            Some(time) if time >= current + 0.025 => time,
            _ => current + self.target_buffer_ms / 1_000.0,
        };
        source.start_with_when(start)?;
        self.next_start_time = Some(start + buffer.duration());
        self.pending_parts.clear();
        Ok(())
    }
}

fn audio_context(sample_rate: u32) -> Result<AudioContext, JsValue> {
    let options = AudioContextOptions::new();
    options.set_latency_hint(&JsValue::from_str("interactive"));
    options.set_sample_rate(sample_rate as f32);
    let window = web_sys::window().ok_or_else(|| error("Browser window unavailable."))?;
    let standard = Reflect::get(&window, &JsValue::from_str("AudioContext"))?;
    if standard.is_function() {
        return AudioContext::new_with_context_options(&options);
    }
    let constructor = Reflect::get(&window, &JsValue::from_str("webkitAudioContext"))?
        .dyn_into::<Function>()
        .map_err(|_| error("Web Audio is unavailable in this browser."))?;
    let args = Array::of1(&options);
    Ok(Reflect::construct(&constructor, &args)?.unchecked_into())
}

async fn fetch(url: &str, signal: &AbortSignal, description: &str) -> Result<Response, JsValue> {
    let options = RequestInit::new();
    options.set_cache(RequestCache::NoStore);
    options.set_signal(Some(signal));
    let request = Request::new_with_str_and_init(url, &options)?;
    let window = web_sys::window().ok_or_else(|| error("Browser window unavailable."))?;
    let response = JsFuture::from(window.fetch_with_request(&request))
        .await?
        .dyn_into::<Response>()?;
    if !response.ok() {
        return Err(error(&format!(
            "{description} failed with HTTP {}.",
            response.status()
        )));
    }
    Ok(response)
}

async fn response_bytes(response: Response) -> Result<Vec<u8>, JsValue> {
    Ok(Uint8Array::new(&JsFuture::from(response.array_buffer()?).await?).to_vec())
}

fn parse_pcm_init(bytes: &[u8]) -> Result<PcmProfile, JsValue> {
    let entry_offset = bytes
        .windows(4)
        .position(|bytes| bytes == b"ipcm")
        .and_then(|offset| offset.checked_sub(4))
        .ok_or_else(|| error("The LL-HLS initialization segment is not PCM."))?;
    let entry = bytes
        .get(entry_offset..)
        .filter(|entry| entry.len() >= 36)
        .ok_or_else(|| error("The PCM sample entry is incomplete."))?;
    let size = u32::from_be_bytes(entry[..4].try_into().unwrap()) as usize;
    let entry = entry
        .get(..size)
        .filter(|entry| entry.len() >= 36)
        .ok_or_else(|| error("The PCM sample entry is incomplete."))?;
    let channel_count = u16::from_be_bytes(entry[24..26].try_into().unwrap()) as u32;
    let bits_per_sample = u16::from_be_bytes(entry[26..28].try_into().unwrap());
    let sample_rate = u16::from_be_bytes(entry[32..34].try_into().unwrap()) as u32;
    let little_endian = entry
        .windows(4)
        .position(|bytes| bytes == b"pcmC")
        .and_then(|offset| entry.get(offset + 8))
        == Some(&1);
    if !(1..=32).contains(&channel_count)
        || !(8_000..=384_000).contains(&sample_rate)
        || bits_per_sample != 24
        || !little_endian
    {
        return Err(error(
            "This PCM profile is not supported by the browser player.",
        ));
    }
    Ok(PcmProfile {
        channel_count,
        sample_rate,
    })
}

struct Part<'a> {
    duration: f64,
    uri: &'a str,
    sequence: u64,
}

fn parse_parts(playlist: &str) -> Vec<Part<'_>> {
    playlist
        .lines()
        .filter_map(|line| {
            let (duration, rest) = line
                .strip_prefix("#EXT-X-PART:DURATION=")?
                .split_once(",URI=\"")?;
            let (uri, _) = rest.split_once('"')?;
            let sequence = uri.strip_prefix("part")?.strip_suffix(".mp4")?;
            Some(Part {
                duration: duration.parse().ok()?,
                uri,
                sequence: sequence.parse().ok()?,
            })
        })
        .collect()
}

fn extract_mdat(mut bytes: &[u8]) -> Result<&[u8], JsValue> {
    while bytes.len() >= 8 {
        let size = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
        if size < 8 || size > bytes.len() {
            break;
        }
        if &bytes[4..8] == b"mdat" {
            return Ok(&bytes[8..size]);
        }
        bytes = &bytes[size..];
    }
    Err(error("The LL-HLS PCM part has no media payload."))
}

fn decode_pcm(bytes: &[u8], channel_count: usize) -> Result<Vec<Vec<f32>>, JsValue> {
    let bytes_per_frame = channel_count * 3;
    if channel_count == 0 || !bytes.len().is_multiple_of(bytes_per_frame) {
        return Err(error("The LL-HLS PCM part has an invalid sample count."));
    }
    let frame_count = bytes.len() / bytes_per_frame;
    let mut channels = (0..channel_count)
        .map(|_| Vec::with_capacity(frame_count))
        .collect::<Vec<_>>();
    for frame in bytes.chunks_exact(bytes_per_frame) {
        for (sample, channel) in frame.as_chunks::<3>().0.iter().zip(&mut channels) {
            let value = i32::from_le_bytes([0, sample[0], sample[1], sample[2]]);
            channel.push(value as f32 / 2_147_483_648.0);
        }
    }
    Ok(channels)
}

fn error(message: &str) -> JsValue {
    js_sys::Error::new(message).into()
}
