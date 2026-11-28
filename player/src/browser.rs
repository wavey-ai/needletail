use std::{cell::RefCell, collections::VecDeque, rc::Rc};

use js_sys::{Array, Date, Function, Object, Promise, Reflect};
use wasm_bindgen::{closure::Closure, prelude::*, JsCast};
use wasm_bindgen_futures::{spawn_local, JsFuture};
use web_sys::{
    Document, Element, Event, EventTarget, HtmlElement, HtmlInputElement, HtmlMediaElement,
    HtmlVideoElement, KeyboardEvent, RequestCache, RequestInit, Response, Url, UrlSearchParams,
    Window,
};

use crate::{
    adaptive_latency::{Adjustment, RollingLatencyWindow, StableLatencyController},
    pcm::PcmPlayer,
    stream_freshness::live_playlist_is_stale,
};

#[path = "ui_playback.rs"]
mod playback;
#[path = "ui_timeline.rs"]
mod timeline;

const DEFAULT_TARGET: f64 = 0.75;
const MAX_TARGET: f64 = 5.0;
const TARGET_KEY: &str = "needletail.liveLatencyTarget";
const ADAPTIVE_KEY: &str = "needletail.adaptiveLatency";
const MODE_KEY: &str = "needletail.playerMode";
const STALE_WINDOW_MS: f64 = 5_000.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Native,
    Hls,
    Pcm,
}

impl Mode {
    fn from_name(value: &str, native: bool) -> Option<Self> {
        match value {
            "native" if native => Some(Self::Native),
            "hls" => Some(Self::Hls),
            "pcm" => Some(Self::Pcm),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Hls => "hls",
            Self::Pcm => "pcm",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Native => "Native player",
            Self::Hls => "HLS.js player",
            Self::Pcm => "PCM player",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AudioFormat {
    Flac,
    Opus,
}

impl AudioFormat {
    fn from_name(value: &str) -> Option<Self> {
        match value {
            "flac" => Some(Self::Flac),
            "opus" => Some(Self::Opus),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Flac => "flac",
            Self::Opus => "opus",
        }
    }

    fn selector_label(self) -> &'static str {
        match self {
            Self::Flac => "Lossless",
            Self::Opus => "Opus",
        }
    }

    fn quality(self) -> &'static str {
        match self {
            Self::Flac => "FLAC",
            Self::Opus => "OPUS",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Flac => "Lossless album audio",
            Self::Opus => "Opus audio",
        }
    }

    fn stream(self, base: u64) -> Option<u64> {
        match self {
            Self::Flac => Some(base),
            Self::Opus => base.checked_add(1_000),
        }
    }
}

struct Elements {
    card: HtmlElement,
    video: HtmlVideoElement,
    stage: HtmlElement,
    empty: HtmlElement,
    empty_kicker: HtmlElement,
    empty_title: HtmlElement,
    empty_copy: HtmlElement,
    start: HtmlElement,
    start_label: HtmlElement,
    tap_target: HtmlElement,
    controls: HtmlElement,
    play: HtmlElement,
    mute: HtmlElement,
    live: HtmlElement,
    fullscreen: HtmlElement,
    share: HtmlElement,
    seek_bar: HtmlInputElement,
    timeline_buffered: HtmlElement,
    timeline_played: HtmlElement,
    toast: HtmlElement,
    live_badge_label: HtmlElement,
    latency_badge: HtmlElement,
    feed: HtmlElement,
    delay: HtmlElement,
    stable_latency: HtmlElement,
    stable_latency_detail: HtmlElement,
    picture_card: HtmlElement,
    picture: HtmlElement,
    quality: HtmlElement,
    audio_format_card: HtmlElement,
    audio_format_controls: Vec<HtmlElement>,
    delivery: Option<HtmlElement>,
    edge_label: HtmlElement,
    edge_pill: HtmlElement,
    header_stream: HtmlElement,
    source_protocol: HtmlElement,
    latency_target: HtmlInputElement,
    latency_target_value: HtmlElement,
    latency_auto: HtmlElement,
    mode_controls: Vec<HtmlElement>,
    transport: HtmlElement,
}

impl Elements {
    fn new(document: &Document) -> Result<Self, JsValue> {
        let element = |selector| select::<HtmlElement>(document, selector);
        Ok(Self {
            card: element("#player-card")?,
            video: select(document, "#video")?,
            stage: element("#video-stage")?,
            empty: element("#empty-state")?,
            empty_kicker: element("#empty-kicker")?,
            empty_title: element("#empty-title")?,
            empty_copy: element("#empty-copy")?,
            start: element("#start-button")?,
            start_label: element("#start-button span")?,
            tap_target: element("#tap-target")?,
            controls: element("#controls")?,
            play: element("#play-button")?,
            mute: element("#mute-button")?,
            live: element("#live-button")?,
            fullscreen: element("#fullscreen-button")?,
            share: element("#share-button")?,
            seek_bar: select(document, "#seek-bar")?,
            timeline_buffered: element("#timeline-buffered")?,
            timeline_played: element("#timeline-played")?,
            toast: element("#toast")?,
            live_badge_label: element("#live-badge span")?,
            latency_badge: element("#latency-badge")?,
            feed: element("#feed-value")?,
            delay: element("#delay-value")?,
            stable_latency: element("#stable-latency-value")?,
            stable_latency_detail: element("#stable-latency-detail")?,
            picture_card: element("#picture-card")?,
            picture: element("#picture-value")?,
            quality: element("#quality-label")?,
            audio_format_card: element("#audio-format-card")?,
            audio_format_controls: select_all(document, "[data-audio-format]")?,
            delivery: element("#delivery-value").ok(),
            edge_label: element("#edge-label")?,
            edge_pill: element("#edge-pill")?,
            header_stream: element("#header-stream-tag")?,
            source_protocol: element("#source-protocol")?,
            latency_target: select(document, "#latency-target")?,
            latency_target_value: element("#latency-target-value")?,
            latency_auto: element("#latency-auto")?,
            mode_controls: select_all(document, "[data-player-mode]")?,
            transport: element("#transport-label")?,
        })
    }
}

type State = Rc<RefCell<Player>>;
type HlsCallback = Closure<dyn FnMut(JsValue, JsValue)>;

struct Hls {
    instance: JsValue,
    callbacks: Vec<HlsCallback>,
}

struct Player {
    window: Window,
    document: Document,
    elements: Elements,
    stream_id: u64,
    stream_id_text: String,
    origin: String,
    source_protocol: Option<&'static str>,
    mode: Mode,
    audio_format: AudioFormat,
    detected_audio_format: Option<AudioFormat>,
    reported_edge_region: String,
    hls: Option<Hls>,
    pcm: Option<PcmPlayer>,
    generation: u64,
    retry_attempt: u32,
    retry_timer: Option<(i32, Closure<dyn FnMut()>)>,
    controls_timer: Option<i32>,
    toast_timer: Option<i32>,
    playback_started: bool,
    playback_pending: bool,
    source_ready: bool,
    seeking_timeline: bool,
    following_edge: bool,
    last_recovery_seek_ms: f64,
    buffered_signature: String,
    latency_target: f64,
    adaptive: bool,
    latency_controller: Option<StableLatencyController>,
    delay_samples: VecDeque<(f64, f64)>,
    rolling_window: RollingLatencyWindow,
    last_playback_progress_ms: f64,
    last_observed_playback_time: f64,
    freshness_pending: bool,
}

#[wasm_bindgen(start)]
pub fn start() -> Result<(), JsValue> {
    console_error_panic_hook::set_once();
    let window = web_sys::window().ok_or("missing browser window")?;
    let document = window.document().ok_or("missing player document")?;
    let elements = Elements::new(&document)?;
    let location = window.location();
    let path = location.pathname()?;
    let first_component = path.split('/').find(|part| !part.is_empty()).unwrap_or("1");
    let (stream_id, stream_id_text) = stream_id_from_url(first_component);
    let query = UrlSearchParams::new_with_str(&location.search()?)?;
    let native = native_supported(&elements.video);
    let mode = query
        .get("player")
        .and_then(|value| Mode::from_name(&value, native))
        .or_else(|| {
            load_setting(&window, MODE_KEY).and_then(|value| Mode::from_name(&value, native))
        })
        .unwrap_or(if native { Mode::Native } else { Mode::Hls });
    let audio_format = query
        .get("format")
        .and_then(|value| AudioFormat::from_name(&value.to_ascii_lowercase()))
        .filter(|format| format.stream(stream_id).is_some())
        .unwrap_or(AudioFormat::Flac);
    let adaptive = load_setting(&window, ADAPTIVE_KEY).as_deref() == Some("auto");
    let latency_target = if adaptive {
        DEFAULT_TARGET
    } else {
        load_setting(&window, TARGET_KEY)
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|value| value.is_finite())
            .map(clamp_target)
            .unwrap_or(DEFAULT_TARGET)
    };
    let source_protocol = match query
        .get("source")
        .map(|value| value.to_ascii_lowercase())
        .as_deref()
    {
        Some("srt") => Some("SRT"),
        Some("rist") => Some("RIST"),
        _ => None,
    };
    let origin = location.origin()?;
    let state = Rc::new(RefCell::new(Player {
        window,
        document,
        elements,
        stream_id,
        stream_id_text,
        origin,
        source_protocol,
        mode,
        audio_format,
        adaptive,
        latency_target,
        detected_audio_format: None,
        reported_edge_region: String::new(),
        hls: None,
        pcm: None,
        generation: 0,
        retry_attempt: 0,
        retry_timer: None,
        controls_timer: None,
        toast_timer: None,
        playback_started: false,
        playback_pending: false,
        source_ready: false,
        seeking_timeline: false,
        following_edge: true,
        last_recovery_seek_ms: f64::NEG_INFINITY,
        buffered_signature: String::new(),
        latency_controller: None,
        delay_samples: VecDeque::new(),
        rolling_window: RollingLatencyWindow::default(),
        last_playback_progress_ms: 0.0,
        last_observed_playback_time: 0.0,
        freshness_pending: false,
    }));
    {
        let mut player = state.borrow_mut();
        text(
            &player.elements.header_stream,
            &format!("STREAM {}", player.stream_id_text),
        );
        text(
            &player.elements.source_protocol,
            player.source_protocol.unwrap_or("DETECTING"),
        );
        player.document.set_title(&format!(
            "Stream {} · Needletail Live",
            player.stream_id_text
        ));
        player.elements.video.set_muted(true);
        player.update_latency_controls();
        player.update_mode_controls();
        player.update_audio_format_controls();
        player.show_waiting("Playback will join automatically when fresh media reaches this edge.");
    }
    Player::bind_events(&state)?;
    Player::load_edge_identity(&state);
    Player::connect(&state);
    Ok(())
}

impl Player {
    fn bind_events(state: &State) -> Result<(), JsValue> {
        let player = state.borrow();
        let elements = &player.elements;
        let video = &elements.video;
        for (target, event, action) in [
            (
                elements.start.as_ref(),
                "click",
                Self::start_clicked as fn(&State),
            ),
            (elements.play.as_ref(), "click", Self::play_clicked),
            (elements.mute.as_ref(), "click", Self::mute_clicked),
            (elements.live.as_ref(), "click", Self::live_clicked),
            (elements.fullscreen.as_ref(), "click", |state| {
                Self::toggle_fullscreen(state, true)
            }),
            (elements.share.as_ref(), "click", Self::share_stream),
            (elements.latency_auto.as_ref(), "click", |state| {
                let mut player = state.borrow_mut();
                if player.mode == Mode::Hls {
                    let enabled = !player.adaptive;
                    player.set_adaptive(enabled);
                }
            }),
            (elements.latency_target.as_ref(), "input", |state| {
                let mut player = state.borrow_mut();
                let target = player.elements.latency_target.value_as_number();
                if target.is_finite() {
                    if player.adaptive {
                        player.set_adaptive(false);
                    }
                    player.apply_latency_target(target, true, true);
                }
            }),
            (elements.seek_bar.as_ref(), "pointerdown", |state| {
                let mut player = state.borrow_mut();
                player.seeking_timeline = true;
                player.schedule_controls_fade();
            }),
            (elements.seek_bar.as_ref(), "input", |state| {
                state.borrow_mut().seek_from_timeline()
            }),
            (elements.seek_bar.as_ref(), "change", |state| {
                let mut player = state.borrow_mut();
                player.seek_from_timeline();
                player.seeking_timeline = false;
                let paused = player.source_ready && player.elements.video.paused();
                drop(player);
                if paused {
                    Self::attempt_playback(state, false);
                }
            }),
            (
                elements.seek_bar.as_ref(),
                "pointerup",
                Self::end_timeline_seek,
            ),
            (
                elements.seek_bar.as_ref(),
                "pointercancel",
                Self::end_timeline_seek,
            ),
            (elements.tap_target.as_ref(), "click", |state| {
                if state.borrow().playback_started {
                    state.borrow_mut().schedule_controls_fade();
                } else {
                    Self::attempt_playback(state, false);
                }
            }),
            (elements.stage.as_ref(), "pointermove", |state| {
                state.borrow_mut().schedule_controls_fade()
            }),
            (video.as_ref(), "loadedmetadata", |state| {
                let mut player = state.borrow_mut();
                if player.mode != Mode::Native {
                    return;
                }
                player.show_video();
                player.set_state("buffering");
                player.update_picture();
                drop(player);
                Self::load_media_identity(state);
            }),
            (video.as_ref(), "canplay", |state| {
                let mut player = state.borrow_mut();
                if player.mode != Mode::Native {
                    return;
                }
                player.show_video();
                let start = !player.playback_started;
                player.update_live_metrics();
                drop(player);
                if start {
                    Self::attempt_playback(state, true);
                }
                Self::load_media_identity(state);
            }),
            (video.as_ref(), "play", |state| {
                let mut player = state.borrow_mut();
                if player.mode != Mode::Pcm {
                    player.show_video();
                    player.set_state("live");
                    player.update_controls();
                }
            }),
            (video.as_ref(), "pause", |state| {
                state.borrow().update_controls()
            }),
            (video.as_ref(), "playing", |state| {
                let player = state.borrow();
                if player.mode != Mode::Pcm {
                    player.set_state("live");
                }
            }),
            (video.as_ref(), "waiting", |state| {
                let mut player = state.borrow_mut();
                player.elements.video.set_playback_rate(1.0);
                if player.mode == Mode::Hls && player.playback_started {
                    let now = player.now();
                    let adjustment = player
                        .latency_controller
                        .as_mut()
                        .and_then(|item| item.note_stall(now));
                    player.apply_adaptive_adjustment(adjustment);
                }
                if player.source_ready && player.mode != Mode::Pcm {
                    player.set_state("buffering");
                }
            }),
            (video.as_ref(), "error", |state| {
                let mut player = state.borrow_mut();
                if player.mode == Mode::Native {
                    player.show_waiting("Native playback could not start. Switch back to HLS.js to watch the stream.");
                }
            }),
            (video.as_ref(), "timeupdate", |state| {
                let mut player = state.borrow_mut();
                if player.mode != Mode::Pcm {
                    player.note_playback_progress();
                    player.update_live_metrics();
                }
            }),
            (video.as_ref(), "progress", Self::update_video_timeline),
            (
                video.as_ref(),
                "durationchange",
                Self::update_video_timeline,
            ),
            (video.as_ref(), "seeking", Self::update_video_timeline),
            (video.as_ref(), "seeked", Self::update_video_timeline),
            (video.as_ref(), "resize", |state| {
                let player = state.borrow();
                if player.mode != Mode::Pcm {
                    player.update_picture();
                }
            }),
            (player.window.as_ref(), "online", Self::connect),
            (player.window.as_ref(), "offline", |state| {
                state.borrow_mut().show_waiting(
                    "Reconnect to the internet and the player will rejoin automatically.",
                )
            }),
            (player.document.as_ref(), "visibilitychange", |state| {
                let mut player = state.borrow_mut();
                if !player.document.hidden() && player.source_ready {
                    if player.following_edge && player.mode == Mode::Hls {
                        player.jump_to_live();
                    } else {
                        player.update_live_metrics();
                    }
                }
            }),
        ] {
            bind(target, event, state, move |state, _| action(state))?;
        }
        for button in &elements.mode_controls {
            let mode = button.get_attribute("data-player-mode").unwrap_or_default();
            bind(button.as_ref(), "click", state, move |state, _| {
                Self::set_mode(state, &mode)
            })?;
        }
        for button in &elements.audio_format_controls {
            if let Some(format) = button
                .get_attribute("data-audio-format")
                .as_deref()
                .and_then(AudioFormat::from_name)
            {
                bind(button.as_ref(), "click", state, move |state, _| {
                    Self::set_audio_format(state, format)
                })?;
            }
        }
        bind(
            player.document.as_ref(),
            "keydown",
            state,
            |state, event| {
                let Some(event) = event.dyn_ref::<KeyboardEvent>() else {
                    return;
                };
                if event
                    .target()
                    .and_then(|target| target.dyn_into::<Element>().ok())
                    .is_some_and(|target| {
                        matches!(target.tag_name().as_str(), "INPUT" | "TEXTAREA")
                    })
                {
                    return;
                }
                if event.code() == "Space" {
                    event.prevent_default();
                    Self::play_clicked(state);
                } else if event.key().eq_ignore_ascii_case("m") {
                    Self::mute_clicked(state);
                } else if event.key().eq_ignore_ascii_case("f") {
                    Self::toggle_fullscreen(state, false);
                }
            },
        )?;
        let state = Rc::clone(state);
        let poll = Closure::<dyn FnMut()>::new(move || {
            state.borrow_mut().update_adaptive();
            Self::check_freshness(&state);
        });
        player
            .window
            .set_interval_with_callback_and_timeout_and_arguments_0(
                poll.as_ref().unchecked_ref(),
                1_000,
            )?;
        poll.forget();
        Ok(())
    }

    fn now(&self) -> f64 {
        self.window
            .performance()
            .map_or_else(Date::now, |performance| performance.now())
    }

    fn set_state(&self, state: &str) {
        let (badge, feed, latency) = match state {
            "connecting" => ("JOINING", "Connecting", "Joining live edge"),
            "buffering" => ("BUFFERING", "Buffering", "Catching up"),
            "live" => ("LIVE", "Live now", "At the live edge"),
            "offline" => ("OFFLINE", "Connection paused", "Check your connection"),
            _ => ("WAITING", "Waiting for ingest", "Waiting for fresh media"),
        };
        let _ = self.elements.card.set_attribute("data-state", state);
        text(&self.elements.live_badge_label, badge);
        text(&self.elements.feed, feed);
        text(&self.elements.latency_badge, latency);
    }

    fn show_waiting(&mut self, message: &str) {
        self.source_ready = false;
        self.elements.empty.set_hidden(false);
        self.elements.start.set_hidden(false);
        let online = self.window.navigator().on_line();
        let kicker = if online {
            format!("{} EDGE IS READY", self.edge_name().to_uppercase())
        } else {
            "YOU ARE OFFLINE".into()
        };
        text(&self.elements.empty_kicker, &kicker);
        text(
            &self.elements.empty_title,
            if online {
                "Waiting for live ingest"
            } else {
                "Reconnect to join the stream"
            },
        );
        text(&self.elements.empty_copy, message);
        text(
            &self.elements.start_label,
            if online {
                "Check live feed"
            } else {
                "Try again"
            },
        );
        self.set_state(if online { "waiting" } else { "offline" });
    }

    fn show_video(&mut self) {
        self.source_ready = true;
        self.elements.empty.set_hidden(true);
        self.schedule_controls_fade();
    }

    fn schedule_controls_fade(&mut self) {
        clear_timer(&self.window, &mut self.controls_timer);
        toggle_class(&self.elements.controls, "visible", true);
        if !self.elements.video.paused() {
            self.controls_timer = hide_class_after(&self.window, &self.elements.controls, 2_800);
        }
    }

    fn toast(&mut self, message: &str) {
        clear_timer(&self.window, &mut self.toast_timer);
        text(&self.elements.toast, message);
        toggle_class(&self.elements.toast, "visible", true);
        self.toast_timer = hide_class_after(&self.window, &self.elements.toast, 2_600);
    }

    fn update_controls(&self) {
        let (paused, muted) = if self.mode == Mode::Pcm {
            self.pcm.as_ref().map_or((true, false), |pcm| {
                let telemetry = pcm.telemetry();
                (telemetry.paused, telemetry.muted)
            })
        } else {
            (self.elements.video.paused(), self.elements.video.muted())
        };
        toggle_class(&self.elements.play, "paused", !paused);
        let _ = self
            .elements
            .play
            .set_attribute("aria-label", if paused { "Play" } else { "Pause" });
        toggle_class(&self.elements.mute, "muted", muted);
        let _ = self
            .elements
            .mute
            .set_attribute("aria-label", if muted { "Unmute" } else { "Mute" });
    }

    fn edge_name(&self) -> &str {
        match self
            .window
            .location()
            .hostname()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "edge-canada.bitneedle.com" => "Canada East",
            "edge-korea.bitneedle.com" => "Korea Central",
            "edge-australia.bitneedle.com" => "Australia Southeast",
            "edge-brazil.bitneedle.com" => "Brazil South",
            "edge-eastasia.bitneedle.com" => "East Asia",
            _ if !self.reported_edge_region.is_empty() => &self.reported_edge_region,
            _ => "Playback",
        }
    }

    fn load_edge_identity(state: &State) {
        let state = Rc::clone(state);
        let window = state.borrow().window.clone();
        spawn_local(async move {
            let status = match fetch(&window, "/api/mesh/local").await {
                Ok(response) => match response.json() {
                    Ok(json) => JsFuture::from(json).await.ok(),
                    Err(_) => None,
                },
                Err(_) => None,
            };
            let mut player = state.borrow_mut();
            if let Some(status) = status {
                let node = property(&status, "node");
                player.reported_edge_region =
                    region_label(&property(&node, "region").as_string().unwrap_or_default());
                let node = property(&node, "node_id")
                    .as_string()
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| "playback edge".into());
                if let Some(element) = &player.elements.delivery {
                    text(element, &format!("{node} · HTTPS"));
                }
                player
                    .elements
                    .edge_pill
                    .set_title(&format!("Connected to {} ({node})", player.edge_name()));
            }
            text(
                &player.elements.edge_label,
                &format!("{} edge", player.edge_name()),
            );
        });
    }

    fn share_stream(state: &State) {
        let player = state.borrow();
        let navigator = player.window.navigator();
        let url = player.window.location().href().unwrap_or_default();
        let data = Object::new();
        set(&data, "title", &player.document.title().into());
        set(&data, "text", &"Watch this Needletail live stream".into());
        set(&data, "url", &url.clone().into());
        let share = call(navigator.as_ref(), "share", &[data.into()]);
        let state = Rc::clone(state);
        spawn_local(async move {
            if let Ok(promise) = share {
                match await_promise(promise).await {
                    Ok(_) => return,
                    Err(error)
                        if property(&error, "name").as_string().as_deref()
                            == Some("AbortError") =>
                    {
                        return
                    }
                    Err(_) => {}
                }
            }
            let clipboard = property(navigator.as_ref(), "clipboard");
            let copied = match call(&clipboard, "writeText", &[url.into()]) {
                Ok(promise) => await_promise(promise).await.is_ok(),
                Err(_) => false,
            };
            state.borrow_mut().toast(if copied {
                "Stream link copied"
            } else {
                "Copy the address from your browser"
            });
        });
    }

    fn toggle_fullscreen(state: &State, report_error: bool) {
        let player = state.borrow();
        let result = if player.document.fullscreen_element().is_some() {
            call(player.document.as_ref(), "exitFullscreen", &[])
        } else {
            call(player.elements.stage.as_ref(), "requestFullscreen", &[])
                .or_else(|_| call(player.elements.video.as_ref(), "webkitEnterFullscreen", &[]))
        };
        let state = Rc::clone(state);
        spawn_local(async move {
            let success = match result {
                Ok(value) => await_promise(value).await.is_ok(),
                Err(_) => false,
            };
            if !success && report_error {
                state.borrow_mut().toast("Full screen is unavailable");
            }
        });
    }
}

fn stream_id_from_url(value: &str) -> (u64, String) {
    if !value.is_empty() && value.len() <= 20 && value.bytes().all(|byte| byte.is_ascii_digit()) {
        if let Ok(stream_id) = value.parse() {
            return (stream_id, value.to_owned());
        }
    }
    (1, "1".into())
}

fn region_label(value: &str) -> String {
    let normalized: String = value
        .to_ascii_lowercase()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    match normalized.as_str() {
        "canadaeast" => "Canada East".into(),
        "centralus" => "Central US".into(),
        "eastasia" => "East Asia".into(),
        "koreacentral" => "Korea Central".into(),
        "australiasoutheast" => "Australia Southeast".into(),
        "brazilsouth" => "Brazil South".into(),
        _ => value
            .split(['-', '_'])
            .filter(|part| !part.is_empty())
            .map(|part| {
                let mut chars = part.chars();
                chars
                    .next()
                    .into_iter()
                    .flat_map(char::to_uppercase)
                    .chain(chars)
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

fn select<T: JsCast>(document: &Document, selector: &str) -> Result<T, JsValue> {
    document
        .query_selector(selector)?
        .ok_or_else(|| JsValue::from_str(&format!("missing player element {selector}")))?
        .dyn_into()
        .map_err(Into::into)
}

fn select_all(document: &Document, selector: &str) -> Result<Vec<HtmlElement>, JsValue> {
    let nodes = document.query_selector_all(selector)?;
    Ok((0..nodes.length())
        .filter_map(|index| nodes.item(index)?.dyn_into().ok())
        .collect())
}

fn bind(
    target: &EventTarget,
    event: &str,
    state: &State,
    action: impl Fn(&State, Event) + 'static,
) -> Result<(), JsValue> {
    let state = Rc::clone(state);
    let handler = Closure::<dyn FnMut(Event)>::new(move |event| action(&state, event));
    target.add_event_listener_with_callback(event, handler.as_ref().unchecked_ref())?;
    handler.forget();
    Ok(())
}

fn text(element: &HtmlElement, value: &str) {
    element.set_text_content(Some(value));
}

fn toggle_class(element: &HtmlElement, class: &str, enabled: bool) {
    let _ = element.class_list().toggle_with_force(class, enabled);
}

fn load_setting(window: &Window, key: &str) -> Option<String> {
    window
        .local_storage()
        .ok()
        .flatten()?
        .get_item(key)
        .ok()
        .flatten()
}

fn save_setting(window: &Window, key: &str, value: &str) {
    if let Ok(Some(storage)) = window.local_storage() {
        let _ = storage.set_item(key, value);
    }
}

fn clear_timer(window: &Window, timer: &mut Option<i32>) {
    if let Some(handle) = timer.take() {
        window.clear_timeout_with_handle(handle);
    }
}

fn hide_class_after(window: &Window, element: &HtmlElement, delay: i32) -> Option<i32> {
    // A plain bound DOM method remains safe when successive timeouts are cancelled.
    let classes = element.class_list();
    let remove: Function = property(classes.as_ref(), "remove").dyn_into().ok()?;
    let callback = remove.bind1(classes.as_ref(), &"visible".into());
    window
        .set_timeout_with_callback_and_timeout_and_arguments_0(callback.unchecked_ref(), delay)
        .ok()
}

fn native_supported(video: &HtmlVideoElement) -> bool {
    !video
        .can_play_type("application/vnd.apple.mpegurl")
        .is_empty()
        || !video.can_play_type("application/x-mpegURL").is_empty()
}

fn clamp_target(value: f64) -> f64 {
    value.clamp(DEFAULT_TARGET, MAX_TARGET)
}

fn property(object: &JsValue, name: &str) -> JsValue {
    Reflect::get(object, &name.into()).unwrap_or(JsValue::UNDEFINED)
}

fn set(object: &JsValue, name: &str, value: &JsValue) {
    let _ = Reflect::set(object, &name.into(), value);
}

fn call(object: &JsValue, name: &str, args: &[JsValue]) -> Result<JsValue, JsValue> {
    let function = property(object, name).dyn_into::<Function>()?;
    function.apply(object, &args.iter().collect::<Array>())
}

fn number(object: &JsValue, name: &str) -> f64 {
    property(object, name).as_f64().unwrap_or(f64::NAN)
}

async fn await_promise(value: JsValue) -> Result<JsValue, JsValue> {
    JsFuture::from(Promise::resolve(&value)).await
}

async fn fetch(window: &Window, url: &str) -> Result<Response, JsValue> {
    let options = RequestInit::new();
    options.set_cache(RequestCache::NoStore);
    let response: Response = JsFuture::from(window.fetch_with_str_and_init(url, &options))
        .await?
        .dyn_into()?;
    if !response.ok() {
        return Err(format!("HTTP {}", response.status()).into());
    }
    Ok(response)
}

async fn fetch_text(window: &Window, url: &str) -> Result<String, JsValue> {
    JsFuture::from(fetch(window, url).await?.text()?)
        .await?
        .as_string()
        .ok_or_else(|| "playlist response must be text".into())
}
