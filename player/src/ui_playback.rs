use super::*;
use crate::{
    native_playback::select_native_playlist_url,
    pcm::{PcmState, PcmStatus},
};

impl Player {
    pub(super) fn connect(state: &State) {
        let mode = {
            let mut player = state.borrow_mut();
            player.destroy_playback();
            player.elements.start.set_hidden(false);
            player.set_state("connecting");
            player.elements.video.set_hidden(player.mode == Mode::Pcm);
            text(
                &player.elements.source_protocol,
                player.source_protocol.unwrap_or("DETECTING"),
            );
            player.mode
        };
        match mode {
            Mode::Pcm => Self::connect_pcm(state),
            Mode::Native => Self::connect_native(state),
            Mode::Hls => Self::connect_hls(state),
        }
    }

    fn destroy_playback(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.clear_retry_timer();
        self.freshness_pending = false;
        self.latency_controller = None;
        self.playback_started = false;
        self.playback_pending = false;
        self.source_ready = false;
        self.following_edge = true;
        self.delay_samples.clear();
        self.rolling_window.reset();
        self.last_recovery_seek_ms = f64::NEG_INFINITY;
        self.last_playback_progress_ms = self.now();
        self.last_observed_playback_time = 0.0;
        if let Some(hls) = self.hls.take() {
            let _ = call(&hls.instance, "destroy", &[]);
        }
        if let Some(pcm) = self.pcm.take() {
            pcm.destroy();
        }
        set(self.window.as_ref(), "__needletailHls", &JsValue::UNDEFINED);
        let _ = self.elements.video.pause();
        let _ = self.elements.video.remove_attribute("src");
        self.elements.video.load();
        self.publish_latency_snapshot();
    }

    fn clear_retry_timer(&mut self) {
        if let Some((handle, _)) = self.retry_timer.take() {
            self.window.clear_timeout_with_handle(handle);
        }
    }

    fn schedule_retry(state: &State) {
        let mut player = state.borrow_mut();
        player.clear_retry_timer();
        let delay = (1_200 << player.retry_attempt.min(3)).min(8_000);
        player.retry_attempt = player.retry_attempt.saturating_add(1);
        let generation = player.generation;
        let weak = Rc::downgrade(state);
        let callback = Closure::<dyn FnMut()>::new(move || {
            if let Some(state) = weak.upgrade() {
                spawn_local(async move {
                    if state.borrow().generation == generation {
                        Self::connect(&state);
                    }
                });
            }
        });
        if let Ok(handle) = player
            .window
            .set_timeout_with_callback_and_timeout_and_arguments_0(
                callback.as_ref().unchecked_ref(),
                delay,
            )
        {
            player.retry_timer = Some((handle, callback));
        }
    }

    fn selected_url(&self, file: &str) -> String {
        let stream = self
            .audio_format
            .stream(self.stream_id)
            .unwrap_or(self.stream_id);
        format!("{}/live/{stream}/{file}", self.origin)
    }

    pub(super) fn set_mode(state: &State, name: &str) {
        let mut player = state.borrow_mut();
        let mode =
            Mode::from_name(name, native_supported(&player.elements.video)).unwrap_or(Mode::Hls);
        if mode == player.mode {
            player.jump_to_live();
            return;
        }
        player.mode = mode;
        save_setting(&player.window, MODE_KEY, mode.name());
        player.update_mode_controls();
        player.update_latency_controls();
        drop(player);
        Self::connect(state);
        state.borrow_mut().toast(mode.label());
    }

    pub(super) fn update_mode_controls(&self) {
        for button in &self.elements.mode_controls {
            update_selected_control(button, "data-player-mode", self.mode.name());
        }
    }

    pub(super) fn set_audio_format(state: &State, format: AudioFormat) {
        let mut player = state.borrow_mut();
        if player.audio_format == format || format.stream(player.stream_id).is_none() {
            return;
        }
        player.audio_format = format;
        if let Ok(url) = player
            .window
            .location()
            .href()
            .and_then(|href| Url::new(&href))
        {
            url.search_params().set("format", format.name());
            if let Ok(history) = player.window.history() {
                let _ = history.replace_state_with_url(
                    &history.state().unwrap_or(JsValue::NULL),
                    "",
                    Some(&url.href()),
                );
            }
        }
        player.update_audio_format_controls();
        drop(player);
        Self::connect(state);
        state
            .borrow_mut()
            .toast(&format!("Switching to {}", format.selector_label()));
    }

    pub(super) fn update_audio_format_controls(&self) {
        for button in &self.elements.audio_format_controls {
            update_selected_control(button, "data-audio-format", self.audio_format.name());
            let unavailable = button.get_attribute("data-audio-format").as_deref() == Some("opus")
                && AudioFormat::Opus.stream(self.stream_id).is_none();
            if unavailable {
                let _ = button.set_attribute("disabled", "");
            } else {
                let _ = button.remove_attribute("disabled");
            }
        }
    }

    pub(super) fn load_media_identity(state: &State) {
        let player = state.borrow();
        let window = player.window.clone();
        let generation = player.generation;
        let url = player.selected_url("master.m3u8");
        drop(player);
        let state = Rc::clone(state);
        spawn_local(async move {
            let Ok(playlist) = fetch_text(&window, &url).await else {
                return;
            };
            let mut player = state.borrow_mut();
            if player.generation != generation {
                return;
            }
            let codecs = master_codecs(&playlist);
            let is_audio = !codecs.is_empty() && codecs.iter().all(|codec| !is_video_codec(codec));
            if is_audio {
                player.detected_audio_format = codecs
                    .iter()
                    .any(|codec| codec.contains("opus"))
                    .then_some(AudioFormat::Opus)
                    .or_else(|| {
                        codecs
                            .iter()
                            .any(|codec| {
                                ["flac", "alac", "ipcm"]
                                    .iter()
                                    .any(|format| codec.contains(format))
                            })
                            .then_some(AudioFormat::Flac)
                    });
                let protocol = match player.detected_audio_format {
                    Some(AudioFormat::Flac) => "FLAC · RAPTORQ FEC",
                    Some(AudioFormat::Opus) => "OPUS · RAPTORQ FEC",
                    None => player.source_protocol.unwrap_or("LIVE AUDIO"),
                };
                text(&player.elements.source_protocol, protocol);
                player.show_audio_picture();
            } else {
                player.detected_audio_format = None;
                player.set_media_type("video");
                text(
                    &player.elements.source_protocol,
                    player.source_protocol.unwrap_or("LIVE VIDEO"),
                );
            }
        });
    }

    pub(super) fn set_media_type(&self, kind: &str) {
        let _ = self.elements.card.set_attribute("data-media-type", kind);
        self.elements.picture_card.set_hidden(kind == "audio");
        self.elements.audio_format_card.set_hidden(kind != "audio");
    }

    pub(super) fn show_audio_picture(&self) {
        self.set_media_type("audio");
        text(
            &self.elements.picture,
            self.detected_audio_format
                .map_or("Live audio", AudioFormat::description),
        );
        text(
            &self.elements.quality,
            self.detected_audio_format
                .map_or("AUDIO", AudioFormat::quality),
        );
        toggle_class(&self.elements.controls, "visible", true);
    }

    fn connect_native(state: &State) {
        let mut player = state.borrow_mut();
        if !native_supported(&player.elements.video) {
            player.elements.empty.set_hidden(false);
            player.elements.start.set_hidden(true);
            text(&player.elements.empty_kicker, "NATIVE PLAYER UNAVAILABLE");
            text(
                &player.elements.empty_title,
                "This browser cannot use native HLS",
            );
            text(
                &player.elements.empty_copy,
                "Switch back to HLS.js to watch the stream.",
            );
            text(&player.elements.transport, "Native HLS unavailable");
            player.set_state("offline");
            return;
        }
        let master = player.selected_url("master.m3u8");
        let media = player.selected_url("stream.m3u8");
        let url = select_native_playlist_url(player.audio_format.name(), &master, &media, |kind| {
            !player.elements.video.can_play_type(kind).is_empty()
        });
        player.elements.video.set_src(url);
        player.elements.video.load();
        text(
            &player.elements.transport,
            "Native LL-HLS · system-managed latency",
        );
        player.update_latency_controls();
        player.set_state("buffering");
        player.start_freshness_monitor();
        drop(player);
        Self::load_media_identity(state);
        Self::attempt_playback(state, true);
    }

    fn connect_hls(state: &State) {
        let mut player = state.borrow_mut();
        let library = property(player.window.as_ref(), "Hls");
        if call(&library, "isSupported", &[])
            .ok()
            .and_then(|value| value.as_bool())
            != Some(true)
        {
            player.elements.empty.set_hidden(false);
            player.elements.start.set_hidden(true);
            text(&player.elements.empty_kicker, "HLS.JS UNAVAILABLE");
            text(
                &player.elements.empty_title,
                "This browser cannot start the player",
            );
            text(
                &player.elements.empty_copy,
                "Switch to native player mode to test this stream in your browser.",
            );
            player.set_state("offline");
            return;
        }
        let events = property(&library, "Events");
        let media_error = property(&property(&library, "ErrorTypes"), "MEDIA_ERROR");
        let version = property(&library, "version")
            .as_string()
            .unwrap_or_default();
        let Some(constructor) = library.dyn_ref::<Function>() else {
            return;
        };
        let config = Object::new();
        let cmcd = Object::new();
        set(&cmcd, "contentId", &player.stream_id_text.clone().into());
        set(&cmcd, "useHeaders", &false.into());
        set(&config, "cmcd", &cmcd);
        for (key, value) in [
            ("lowLatencyMode", true),
            ("preferManagedMediaSource", true),
            ("enableWorker", true),
            ("startFragPrefetch", true),
            ("testBandwidth", false),
            ("liveDurationInfinity", true),
        ] {
            set(&config, key, &value.into());
        }
        for (key, value) in [
            ("backBufferLength", 12.0),
            ("maxBufferLength", 4.0),
            ("maxBufferSize", 160_000_000.0),
            ("liveSyncDuration", player.latency_target),
            ("liveMaxLatencyDuration", player.max_latency()),
            ("maxLiveSyncPlaybackRate", 1.06),
            ("liveSyncOnStallIncrease", 0.0),
            ("maxBufferHole", 0.25),
            ("highBufferWatchdogPeriod", 0.25),
            ("nudgeOffset", 0.1),
            ("nudgeMaxRetry", 8.0),
        ] {
            set(&config, key, &value.into());
        }
        set(&config, "liveSyncMode", &"buffered".into());
        let args = Array::of1(&config);
        let Ok(instance) = Reflect::construct(constructor, &args) else {
            player.show_waiting("This browser could not initialize HLS.js.");
            return;
        };
        let mut hls = Hls {
            instance,
            callbacks: Vec::new(),
        };
        let generation = player.generation;
        for (event, action) in [
            (
                "MEDIA_ATTACHED",
                Self::hls_media_attached as fn(&State, JsValue),
            ),
            ("MANIFEST_PARSED", Self::hls_manifest_parsed),
            ("FRAG_LOADED", Self::hls_fragment_loaded),
            ("FRAG_BUFFERED", Self::hls_fragment_buffered),
            ("LEVEL_LOADED", Self::hls_level_loaded),
            ("LEVEL_SWITCHED", |state, _| state.borrow().update_picture()),
        ] {
            hls.bind(&events, event, state, generation, action);
        }
        hls.bind(&events, "ERROR", state, generation, move |state, data| {
            Self::hls_error(state, &data, &media_error)
        });
        let instance = hls.instance.clone();
        set(player.window.as_ref(), "__needletailHls", &instance);
        player.hls = Some(hls);
        if player.adaptive {
            player.start_adaptive();
        }
        text(
            &player.elements.transport,
            &format!("HLS.js {version} · adaptive low latency"),
        );
        player.update_latency_controls();
        let video = player.elements.video.clone();
        drop(player);
        if call(&instance, "attachMedia", &[video.into()]).is_err() {
            state.borrow_mut().show_waiting(
                "The browser could not attach playback. Retrying when the edge is available.",
            );
            Self::schedule_retry(state);
        }
    }

    fn hls_media_attached(state: &State, _data: JsValue) {
        let player = state.borrow();
        if let Some(hls) = &player.hls {
            let _ = call(
                &hls.instance,
                "loadSource",
                &[player.selected_url("master.m3u8").into()],
            );
        }
    }

    fn hls_manifest_parsed(state: &State, _data: JsValue) {
        let mut player = state.borrow_mut();
        player.retry_attempt = 0;
        player.show_video();
        player.set_state("buffering");
        player.start_freshness_monitor();
        drop(player);
        Self::load_media_identity(state);
    }

    fn hls_fragment_loaded(state: &State, data: JsValue) {
        let mut player = state.borrow_mut();
        let Some(controller) = player.latency_controller.as_mut() else {
            return;
        };
        let mut stats = property(&property(&data, "part"), "stats");
        if stats.is_null() || stats.is_undefined() {
            stats = property(&property(&data, "frag"), "stats");
        }
        let loading = property(&stats, "loading");
        let start = number(&loading, "start");
        let end = number(&loading, "end");
        if start.is_finite() && end.is_finite() && end >= start {
            controller.observe_fetch((end - start) / 1_000.0);
            player.publish_latency_snapshot();
        }
    }

    fn hls_fragment_buffered(state: &State, _data: JsValue) {
        let mut player = state.borrow_mut();
        if player.elements.video.ready_state() >= HtmlMediaElement::HAVE_CURRENT_DATA {
            player.show_video();
        }
        let startup_buffer = (player.latency_target * 0.8).clamp(0.25, 0.55);
        let start = !player.playback_started && player.buffered_ahead() >= startup_buffer;
        if start {
            player.seek_to_live(false);
        }
        player.hold_live_edge();
        player.update_live_metrics();
        drop(player);
        if start {
            Self::attempt_playback(state, true);
        }
    }

    fn hls_level_loaded(state: &State, data: JsValue) {
        let mut player = state.borrow_mut();
        player.observe_playlist_timing(&property(&data, "details"));
        if !player.playback_started {
            player.seek_to_live(false);
        }
        player.hold_live_edge();
    }

    fn hls_error(state: &State, data: &JsValue, media_error: &JsValue) {
        if property(data, "fatal").as_bool() != Some(true) {
            return;
        }
        let mut player = state.borrow_mut();
        if property(data, "type") == *media_error && player.source_ready {
            if let Some(hls) = &player.hls {
                let _ = call(&hls.instance, "recoverMediaError", &[]);
            }
            player.set_state("buffering");
        } else {
            player.show_waiting(
                "The edge is online. Playback will begin when fresh media is published.",
            );
            drop(player);
            Self::schedule_retry(state);
        }
    }

    pub(super) fn attempt_playback(state: &State, keep_muted: bool) {
        let mut player = state.borrow_mut();
        if player.playback_pending || player.mode == Mode::Pcm {
            return;
        }
        player.playback_pending = true;
        let video = player.elements.video.clone();
        let generation = player.generation;
        if !keep_muted {
            video.set_muted(false);
        }
        let first_play = video.play();
        drop(player);
        let state = Rc::clone(state);
        spawn_local(async move {
            let first_succeeded = play_result(first_play).await;
            if state.borrow().generation != generation {
                return;
            }
            let succeeded = if first_succeeded {
                true
            } else {
                video.set_muted(true);
                play_result(video.play()).await
            };
            let mut player = state.borrow_mut();
            if player.generation != generation {
                return;
            }
            player.playback_pending = false;
            if succeeded {
                player.playback_started = true;
                player.show_video();
                if !first_succeeded {
                    player.toast("Tap the sound button to unmute");
                }
            } else {
                player.elements.empty.set_hidden(false);
                text(&player.elements.empty_kicker, "SIGNAL FOUND");
                text(&player.elements.empty_title, "The live stream is ready");
                text(
                    &player.elements.empty_copy,
                    "Tap play to join the broadcast.",
                );
                text(&player.elements.start_label, "Play live");
            }
            player.update_controls();
        });
    }

    fn connect_pcm(state: &State) {
        let mut player = state.borrow_mut();
        text(&player.elements.source_protocol, "LL-HLS PCM");
        text(&player.elements.picture, "PCM audio");
        text(&player.elements.quality, "PCM");
        player.elements.empty.set_hidden(false);
        text(
            &player.elements.empty_kicker,
            &format!("{} PCM MONITOR", player.edge_name().to_uppercase()),
        );
        text(&player.elements.empty_title, "Preparing lossless audio");
        text(
            &player.elements.empty_copy,
            "The player is reading the live PCM rendition.",
        );
        player.elements.start.set_hidden(true);
        toggle_class(&player.elements.controls, "visible", true);
        player.elements.seek_bar.set_disabled(true);
        text(&player.elements.transport, "LL-HLS PCM · Web Audio");
        let playlist = format!(
            "{}/live/{}/stream.m3u8",
            player.origin, player.stream_id_text
        );
        let target = (player.latency_target * 1_000.0).max(100.0);
        let generation = player.generation;
        let weak = Rc::downgrade(state);
        let pcm = PcmPlayer::new(&playlist, target, move |status| {
            if let Some(state) = weak.upgrade() {
                spawn_local(async move {
                    let mut player = state.borrow_mut();
                    if player.generation == generation {
                        player.update_pcm_status(status);
                    }
                });
            }
        });
        let pcm = match pcm {
            Ok(pcm) => pcm,
            Err(error) => {
                player.pcm_error(&error, "Audio could not start");
                return;
            }
        };
        player.pcm = Some(pcm.clone());
        drop(player);
        let state = Rc::clone(state);
        spawn_local(async move {
            let profile = pcm.initialize().await;
            let mut player = state.borrow_mut();
            if player.generation != generation {
                return;
            }
            match profile {
                Ok(profile) => {
                    text(
                        &player.elements.picture,
                        &format!("{} channels · PCM 24-bit", profile.channel_count),
                    );
                    player.show_pcm_ready();
                    player.update_controls();
                }
                Err(error) => player.pcm_error(&error, "Audio could not start"),
            }
        });
    }

    fn show_pcm_ready(&mut self) {
        self.playback_started = false;
        self.elements.empty.set_hidden(false);
        text(&self.elements.empty_title, "Live PCM audio is ready");
        text(
            &self.elements.empty_copy,
            &format!(
                "Select Start audio to listen from the {} edge.",
                self.edge_name()
            ),
        );
        text(&self.elements.start_label, "Start audio");
        self.elements.start.set_hidden(false);
        self.set_state("waiting");
    }

    fn pcm_error(&self, error: &JsValue, title: &str) {
        self.elements.empty.set_hidden(false);
        text(&self.elements.empty_kicker, "PCM PLAYER ERROR");
        text(&self.elements.empty_title, title);
        text(
            &self.elements.empty_copy,
            &error_message(error, "The PCM stream is unavailable."),
        );
        text(&self.elements.start_label, "Try again");
        self.elements.start.set_hidden(false);
        self.set_state("offline");
    }

    fn update_pcm_status(&mut self, status: PcmStatus) {
        self.elements.video.set_hidden(true);
        toggle_class(&self.elements.controls, "visible", true);
        if let Some(profile) = status.profile {
            text(
                &self.elements.picture,
                &format!("{} channels · PCM 24-bit", profile.channel_count),
            );
        }
        let telemetry = status.telemetry;
        let buffered = format!("{:.0} ms buffered", telemetry.scheduled_ms);
        let missing = telemetry.missing_parts;
        text(&self.elements.delay, &buffered);
        text(
            &self.elements.latency_badge,
            &if missing == 0 {
                buffered
            } else {
                format!("{missing} missing parts")
            },
        );
        toggle_class(&self.elements.live, "behind", missing > 0);
        match status.state {
            PcmState::Live => {
                self.playback_started = true;
                self.elements.empty.set_hidden(false);
                text(
                    &self.elements.empty_kicker,
                    &format!("{} PCM MONITOR", self.edge_name().to_uppercase()),
                );
                text(&self.elements.empty_title, "Live PCM audio");
                let detail = if missing > 0 {
                    format!("{missing} LL-HLS parts were unavailable to this browser.")
                } else {
                    format!(
                        "{} LL-HLS parts received with no detected gaps.",
                        telemetry.received_parts
                    )
                };
                text(&self.elements.empty_copy, &detail);
                self.elements.start.set_hidden(true);
                self.set_state("live");
            }
            PcmState::Buffering => {
                self.elements.empty.set_hidden(false);
                text(&self.elements.empty_title, "Buffering live PCM audio");
                text(
                    &self.elements.empty_copy,
                    "Playback will start when the protection buffer is ready.",
                );
                self.elements.start.set_hidden(true);
                self.set_state("buffering");
            }
            PcmState::Paused | PcmState::Ready => self.show_pcm_ready(),
            PcmState::Error => {
                self.pcm_error(&status.error.unwrap_or(JsValue::UNDEFINED), "Audio stopped")
            }
        }
        self.update_controls();
    }

    fn attempt_pcm_playback(state: &State) {
        let player = state.borrow();
        let pcm = player.pcm.clone();
        let generation = player.generation;
        drop(player);
        let Some(pcm) = pcm else {
            Self::connect(state);
            return;
        };
        let state = Rc::clone(state);
        spawn_local(async move {
            let result = pcm.resume().await;
            let mut player = state.borrow_mut();
            if player.generation != generation {
                return;
            }
            match result {
                Ok(()) => player.playback_started = true,
                Err(error) => {
                    text(
                        &player.elements.empty_copy,
                        &error_message(&error, "Audio could not start."),
                    );
                    player.elements.start.set_hidden(false);
                }
            }
            player.update_controls();
        });
    }

    pub(super) fn start_clicked(state: &State) {
        let (mode, ready) = {
            let player = state.borrow();
            (player.mode, player.source_ready)
        };
        if mode == Mode::Pcm {
            Self::attempt_pcm_playback(state);
        } else if ready {
            Self::attempt_playback(state, false);
        } else {
            Self::connect(state);
        }
    }

    pub(super) fn play_clicked(state: &State) {
        let player = state.borrow();
        if player.mode == Mode::Pcm {
            let pcm = player.pcm.clone().filter(|pcm| !pcm.telemetry().paused);
            drop(player);
            if let Some(pcm) = pcm {
                spawn_local(async move {
                    let _ = pcm.pause().await;
                });
            } else {
                Self::attempt_pcm_playback(state);
            }
        } else if player.elements.video.paused() {
            drop(player);
            Self::attempt_playback(state, false);
        } else {
            let _ = player.elements.video.pause();
        }
    }

    pub(super) fn mute_clicked(state: &State) {
        let player = state.borrow();
        if player.mode == Mode::Pcm {
            if let Some(pcm) = &player.pcm {
                pcm.set_muted(!pcm.telemetry().muted);
            }
        } else {
            player
                .elements
                .video
                .set_muted(!player.elements.video.muted());
        }
        player.update_controls();
    }

    pub(super) fn live_clicked(state: &State) {
        let mut player = state.borrow_mut();
        if player.mode == Mode::Pcm {
            if let Some(pcm) = player.pcm.clone() {
                spawn_local(async move {
                    let _ = pcm.jump_to_live().await;
                });
            }
        } else {
            player.jump_to_live();
        }
    }

    fn start_freshness_monitor(&mut self) {
        self.last_playback_progress_ms = self.now();
        self.last_observed_playback_time = self.elements.video.current_time();
    }

    pub(super) fn note_playback_progress(&mut self) {
        let current = self.elements.video.current_time();
        if current.is_finite() && current > self.last_observed_playback_time + 0.02 {
            self.last_observed_playback_time = current;
            self.last_playback_progress_ms = self.now();
        }
    }

    pub(super) fn check_freshness(state: &State) {
        let mut player = state.borrow_mut();
        if player.freshness_pending
            || player.mode == Mode::Pcm
            || !player.playback_started
            || !player.source_ready
            || player.now() - player.last_playback_progress_ms <= STALE_WINDOW_MS
        {
            return;
        }
        player.freshness_pending = true;
        let window = player.window.clone();
        let url = player.selected_url("stream.m3u8");
        let generation = player.generation;
        drop(player);
        let state = Rc::clone(state);
        spawn_local(async move {
            let result = fetch_text(&window, &url).await;
            let mut player = state.borrow_mut();
            if player.generation != generation {
                return;
            }
            player.freshness_pending = false;
            if result.is_ok_and(|playlist| {
                live_playlist_is_stale(&playlist, Date::now(), STALE_WINDOW_MS)
            }) {
                player.show_waiting(
                    "This live feed has ended. Playback will reconnect when new media arrives.",
                );
                let _ = player.elements.video.pause();
                drop(player);
                Self::schedule_retry(&state);
            }
        });
    }
}

impl Hls {
    fn bind(
        &mut self,
        events: &JsValue,
        name: &str,
        state: &State,
        generation: u64,
        action: impl Fn(&State, JsValue) + 'static,
    ) {
        let event = property(events, name);
        let weak = Rc::downgrade(state);
        let action = Rc::new(action);
        let callback = HlsCallback::new(move |_, data| {
            if let Some(state) = weak.upgrade() {
                let action = Rc::clone(&action);
                // HLS.js can emit during a method call. Queue Rust state changes after that call.
                spawn_local(async move {
                    if state.borrow().generation == generation {
                        action(&state, data);
                    }
                });
            }
        });
        if call(&self.instance, "on", &[event, callback.as_ref().clone()]).is_ok() {
            self.callbacks.push(callback);
        }
    }
}

fn update_selected_control(button: &HtmlElement, attribute: &str, selected: &str) {
    let active = button.get_attribute(attribute).as_deref() == Some(selected);
    toggle_class(button, "active", active);
    let _ = button.set_attribute("aria-pressed", if active { "true" } else { "false" });
}

fn master_codecs(playlist: &str) -> Vec<String> {
    playlist
        .to_ascii_lowercase()
        .split("codecs=\"")
        .skip(1)
        .filter_map(|attribute| attribute.split_once('"').map(|(list, _)| list))
        .flat_map(|list| {
            list.split(',')
                .map(str::trim)
                .filter(|codec| !codec.is_empty())
                .map(str::to_owned)
        })
        .collect()
}

fn is_video_codec(codec: &str) -> bool {
    [
        "avc1", "avc3", "hev1", "hvc1", "av01", "vp09", "vp9", "dvh1", "dvhe",
    ]
    .iter()
    .any(|prefix| codec.starts_with(prefix))
}

async fn play_result(promise: Result<Promise, JsValue>) -> bool {
    match promise {
        Ok(promise) => JsFuture::from(promise).await.is_ok(),
        Err(_) => false,
    }
}

fn error_message(error: &JsValue, fallback: &str) -> String {
    property(error, "message")
        .as_string()
        .or_else(|| error.as_string())
        .unwrap_or_else(|| fallback.into())
}
