use super::*;

const DELAY_AVERAGE_WINDOW_MS: f64 = 1_000.0;
const MIN_RECOVERY_BUFFER: f64 = 0.25;
const CATCH_UP_BUFFER: f64 = 0.75;
const RECOVERY_SEEK_COOLDOWN_MS: f64 = 1_800.0;

impl Player {
    pub(super) fn max_latency(&self) -> f64 {
        (self.latency_target + 0.65).max(self.latency_target * 1.9)
    }

    pub(super) fn update_latency_controls(&self) {
        let slider = &self.elements.latency_target;
        slider.set_value_as_number(self.latency_target);
        let native = self.mode == Mode::Native;
        let adaptive = self.mode == Mode::Hls && self.adaptive;
        let display = if native {
            "Native managed".into()
        } else if adaptive {
            let phase = self
                .latency_controller
                .as_ref()
                .map_or("learning", |controller| {
                    controller.snapshot(self.now()).phase
                });
            format!("Auto · {} · {phase}", format_target(self.latency_target))
        } else {
            format_target(self.latency_target)
        };
        text(&self.elements.latency_target_value, &display);
        slider.set_disabled(native || adaptive);
        slider.set_title("Live-edge target");
        let button = &self.elements.latency_auto;
        let _ = button.set_attribute("aria-pressed", if adaptive { "true" } else { "false" });
        toggle_class(button, "active", adaptive);
        if self.mode == Mode::Hls {
            let _ = button.remove_attribute("disabled");
        } else {
            let _ = button.set_attribute("disabled", "");
        }
    }

    pub(super) fn apply_latency_target(&mut self, value: f64, announce: bool, jump: bool) {
        let target = clamp_target(value);
        let changed = (target - self.latency_target).abs() >= 0.001;
        self.latency_target = target;
        save_setting(&self.window, TARGET_KEY, &target.to_string());
        self.update_latency_controls();
        self.set_edge_tracking(true, 0.0);
        if let Some(hls) = &self.hls {
            set(
                &property(&hls.instance, "config"),
                "liveSyncDuration",
                &target.into(),
            );
        }
        if let Some(pcm) = &self.pcm {
            pcm.set_target_buffer_ms(target * 1_000.0);
        }
        self.hold_live_edge();
        self.update_live_metrics();
        if jump {
            self.seek_to_live(false);
        }
        if announce && changed {
            self.toast(&format!("Target {}", format_target(target)));
        } else if announce && jump {
            self.jump_to_live();
        }
    }

    pub(super) fn set_adaptive(&mut self, enabled: bool) {
        self.adaptive = enabled;
        save_setting(
            &self.window,
            ADAPTIVE_KEY,
            if enabled { "auto" } else { "manual" },
        );
        if enabled && self.mode == Mode::Hls {
            self.start_adaptive();
            self.toast("Automatic latency is on");
        } else {
            self.latency_controller = None;
            self.publish_latency_snapshot();
            self.toast("Set latency manually");
        }
        self.update_latency_controls();
    }

    pub(super) fn start_adaptive(&mut self) {
        let controller =
            StableLatencyController::new(DEFAULT_TARGET, DEFAULT_TARGET, MAX_TARGET, self.now());
        self.latency_controller = Some(controller);
        let details = self.latest_hls_level();
        self.observe_playlist_timing(&details);
        if let Some(target) = self
            .latency_controller
            .as_ref()
            .map(|controller| controller.target_seconds)
        {
            self.apply_latency_target(target, false, false);
        }
        self.publish_latency_snapshot();
    }

    pub(super) fn observe_playlist_timing(&mut self, details: &JsValue) {
        if details.is_null() || details.is_undefined() {
            return;
        }
        let now = self.now();
        if let Some(controller) = &mut self.latency_controller {
            let adjustment = controller.observe_server(
                number(details, "partTarget"),
                number(details, "partHoldBack"),
                now,
            );
            self.apply_adaptive_adjustment(adjustment);
        }
    }

    pub(super) fn apply_adaptive_adjustment(&mut self, adjustment: Option<Adjustment>) {
        if let Some(adjustment) = adjustment {
            self.apply_latency_target(adjustment.target, false, false);
        } else {
            self.update_latency_controls();
            self.publish_latency_snapshot();
        }
    }

    pub(super) fn update_adaptive(&mut self) {
        if self.mode != Mode::Hls || self.latency_controller.is_none() {
            return;
        }
        let playing = self.playback_started && !self.elements.video.paused() && self.following_edge;
        let buffered = self.buffered_ahead();
        let now = self.now();
        if let Some(controller) = &mut self.latency_controller {
            let adjustment = controller.observe_playback(buffered, playing, now);
            self.apply_adaptive_adjustment(adjustment);
        }
    }

    pub(super) fn publish_latency_snapshot(&mut self) {
        let now = self.now();
        let rolling = self.rolling_window.snapshot(now);
        let rolling_js = Object::new();
        set(&rolling_js, "phase", &rolling.phase.into());
        set(&rolling_js, "windowSeconds", &rolling.window_seconds.into());
        set(
            &rolling_js,
            "coverageSeconds",
            &rolling.coverage_seconds.into(),
        );
        set(
            &rolling_js,
            "sampleCount",
            &(rolling.sample_count as f64).into(),
        );
        for (key, value) in [
            ("latencySeconds", rolling.latency_seconds),
            ("medianSeconds", rolling.median_seconds),
            ("spreadSeconds", rolling.spread_seconds),
        ] {
            set(&rolling_js, key, &optional_number(value));
        }

        let data = Object::new();
        let mode = if self.mode == Mode::Native {
            "native-managed"
        } else if self.adaptive {
            "adaptive"
        } else {
            "manual"
        };
        set(&data, "mode", &mode.into());
        set(&data, "targetSeconds", &self.latency_target.into());
        set(
            &data,
            "liveDelaySeconds",
            &optional_number(self.live_delay()),
        );
        set(&data, "bufferedSeconds", &self.buffered_ahead().into());
        set(&data, "rollingWindow", &rolling_js);
        if let Some(controller) = &self.latency_controller {
            let snapshot = controller.snapshot(now);
            let info = Object::new();
            set(&info, "phase", &snapshot.phase.into());
            set(&info, "targetSeconds", &snapshot.target_seconds.into());
            set(
                &info,
                "safeFloorSeconds",
                &snapshot.safe_floor_seconds.into(),
            );
            set(
                &info,
                "partTargetSeconds",
                &snapshot.part_target_seconds.into(),
            );
            set(
                &info,
                "fetchP95Seconds",
                &optional_number(snapshot.fetch_p95_seconds),
            );
            let adjustments = Array::new();
            for adjustment in snapshot.adjustments {
                let value = Object::new();
                set(&value, "atMs", &adjustment.at_ms.into());
                set(&value, "previous", &adjustment.previous.into());
                set(&value, "target", &adjustment.target.into());
                set(&value, "reason", &adjustment.reason.into());
                adjustments.push(&value);
            }
            set(&info, "adjustments", &adjustments);
            set(&data, "controller", &info);
        }
        set(self.window.as_ref(), "__needletailLatency", &data);
        let label = match rolling.phase {
            "stable" => "Stable",
            "variable" => "Variable",
            _ => "Learning",
        };
        let display = rolling.latency_seconds.map_or_else(
            || label.to_owned(),
            |latency| format!("{} · {label}", format_delay(Some(latency))),
        );
        text(&self.elements.stable_latency, &display);
        let _ = self
            .elements
            .stable_latency
            .set_attribute("data-phase", rolling.phase);
        let detail = if rolling.phase == "learning" {
            let coverage = rolling.coverage_seconds.round().min(rolling.window_seconds);
            format!("{coverage} of {} s measured", rolling.window_seconds)
        } else {
            format!(
                "P95 over {} s · {} range",
                rolling.window_seconds,
                format_delay(rolling.spread_seconds)
            )
        };
        text(&self.elements.stable_latency_detail, &detail);
    }

    pub(super) fn buffered_ahead(&self) -> f64 {
        let buffered = self.elements.video.buffered();
        let current = self
            .elements
            .video
            .current_time()
            .max(buffered.start(0).unwrap_or(0.0));
        let remaining = video_ranges(&buffered)
            .find(|(start, end)| (*start..=*end).contains(&current))
            .map_or(0.0, |(_, end)| (end - current).max(0.0));
        remaining
    }

    fn latest_hls_level(&self) -> JsValue {
        self.hls.as_ref().map_or(JsValue::UNDEFINED, |hls| {
            property(&hls.instance, "latestLevelDetails")
        })
    }

    fn seekable_window(&self) -> Option<(f64, f64)> {
        video_ranges(&self.elements.video.seekable())
            .next_back()
            .or_else(|| {
                finite(number(&self.latest_hls_level(), "edge"))
                    .map(|edge| ((edge - 12.0).max(0.0), edge))
            })
    }

    fn target_live_position(&self) -> Option<f64> {
        self.hls
            .as_ref()
            .and_then(|hls| finite(number(&hls.instance, "liveSyncPosition")))
            .or_else(|| {
                self.seekable_window()
                    .map(|(_, end)| (end - self.latency_target).max(0.0))
            })
    }

    pub(super) fn seek_to_live(&self, force: bool) -> bool {
        let Some(target) = self.target_live_position() else {
            return false;
        };
        let video = &self.elements.video;
        if video.seekable().start(0).is_ok_and(|start| target < start) {
            return false;
        }
        let candidate = video_ranges(&video.buffered())
            .rev()
            .find_map(|(start, end)| {
                if !(start - 0.05..=end).contains(&target) {
                    return None;
                }
                let candidate = target.min(end - MIN_RECOVERY_BUFFER);
                (candidate >= start).then_some(candidate)
            })
            .or_else(|| force.then_some(target));
        if let Some(position) =
            candidate.filter(|position| (video.current_time() - position).abs() >= 0.12)
        {
            video.set_current_time(position);
            true
        } else {
            false
        }
    }

    pub(super) fn hold_live_edge(&mut self) {
        let video = &self.elements.video;
        if self.mode != Mode::Hls
            || !self.playback_started
            || video.paused()
            || !self.following_edge
        {
            return;
        }
        let Some(delay) = self.live_delay() else {
            return;
        };
        let max_latency = self.max_latency();
        let panic_latency = (max_latency + 0.5).max(self.latency_target + 1.05);
        if delay > panic_latency {
            let now = self.now();
            if now - self.last_recovery_seek_ms >= RECOVERY_SEEK_COOLDOWN_MS
                && self.seek_to_live(false)
            {
                self.last_recovery_seek_ms = now;
            }
            video.set_playback_rate(1.0);
        } else {
            let catch_up = delay > max_latency && self.buffered_ahead() >= CATCH_UP_BUFFER;
            video.set_playback_rate(if catch_up { 1.04 } else { 1.0 });
        }
    }

    pub(super) fn jump_to_live(&mut self) {
        self.set_edge_tracking(true, 0.0);
        if self.seek_to_live(true) {
            self.elements.video.set_playback_rate(1.0);
            self.toast("Back at the live edge");
        }
    }

    fn set_edge_tracking(&mut self, enabled: bool, window_duration: f64) {
        self.following_edge = enabled;
        if let Some(hls) = &self.hls {
            let max_delay = if enabled {
                self.max_latency()
            } else {
                (window_duration + 1.0).max(30.0)
            };
            set(
                &property(&hls.instance, "config"),
                "liveMaxLatencyDuration",
                &max_delay.into(),
            );
        }
    }

    pub(super) fn seek_from_timeline(&mut self) {
        let Some((start, end)) = self.seekable_window() else {
            return;
        };
        let duration = end - start;
        if duration <= 0.0 {
            return;
        }
        let fraction = self.elements.seek_bar.value_as_number() / self.timeline_max();
        if fraction >= 0.995 {
            self.jump_to_live();
        } else {
            self.set_edge_tracking(false, duration);
            self.elements
                .video
                .set_current_time(start + duration * fraction);
            self.elements.video.set_playback_rate(1.0);
        }
        self.update_timeline();
    }

    pub(super) fn end_timeline_seek(state: &State) {
        let mut player = state.borrow_mut();
        player.seeking_timeline = false;
        player.update_timeline();
    }

    pub(super) fn update_video_timeline(state: &State) {
        let mut player = state.borrow_mut();
        if player.mode != Mode::Pcm {
            player.update_timeline();
        }
    }

    fn timeline_max(&self) -> f64 {
        self.elements.seek_bar.max().parse().unwrap_or(100.0)
    }

    fn update_timeline(&mut self) {
        let Some((start, end)) = self.seekable_window() else {
            self.elements.seek_bar.set_disabled(true);
            let _ = self
                .elements
                .timeline_played
                .style()
                .set_property("width", "0%");
            self.render_buffered_ranges(&[]);
            let _ = self
                .elements
                .seek_bar
                .set_attribute("aria-valuetext", "Live window unavailable");
            return;
        };
        let duration = end - start;
        if !duration.is_finite() || duration <= 0.0 {
            return;
        }
        self.elements.seek_bar.set_disabled(false);
        let current = self.elements.video.current_time().clamp(start, end);
        let fraction = (current - start) / duration;
        let _ = self
            .elements
            .timeline_played
            .style()
            .set_property("width", &format!("{}%", fraction * 100.0));
        let ranges: Vec<_> = video_ranges(&self.elements.video.buffered())
            .filter_map(|(range_start, range_end)| {
                let range_start = range_start.max(start);
                let range_end = range_end.min(end);
                (range_end > range_start).then_some((
                    (range_start - start) * 100.0 / duration,
                    (range_end - range_start) * 100.0 / duration,
                ))
            })
            .collect();
        self.render_buffered_ranges(&ranges);
        let delay = (end - current).max(0.0);
        let value = if delay < 0.1 {
            "At live edge".into()
        } else {
            format!("{} behind live", format_delay(Some(delay)))
        };
        let _ = self
            .elements
            .seek_bar
            .set_attribute("aria-valuetext", &value);
        if !self.seeking_timeline {
            self.elements
                .seek_bar
                .set_value_as_number((fraction * self.timeline_max()).round());
        }
    }

    fn render_buffered_ranges(&mut self, ranges: &[(f64, f64)]) {
        let signature: String = ranges
            .iter()
            .map(|(left, width)| format!("{left:.2}:{width:.2},"))
            .collect();
        if signature == self.buffered_signature {
            return;
        }
        self.buffered_signature = signature;
        self.elements.timeline_buffered.set_text_content(None);
        for (left, width) in ranges {
            let Ok(range) = self
                .document
                .create_element("span")
                .and_then(|range| range.dyn_into::<HtmlElement>().map_err(JsValue::from))
            else {
                continue;
            };
            let _ = range.style().set_property("left", &format!("{left}%"));
            let _ = range.style().set_property("width", &format!("{width}%"));
            let _ = self.elements.timeline_buffered.append_child(&range);
        }
    }

    fn live_delay(&self) -> Option<f64> {
        self.hls
            .as_ref()
            .and_then(|hls| finite(number(&hls.instance, "latency")))
            .or_else(|| {
                video_ranges(&self.elements.video.seekable())
                    .next_back()
                    .map(|(_, end)| end - self.elements.video.current_time())
            })
            .map(|delay| delay.max(0.0))
    }

    fn rolling_delay_average(&mut self, delay: Option<f64>, now: f64) -> Option<f64> {
        if let Some(delay) = delay {
            self.delay_samples.push_back((now, delay));
        }
        while self
            .delay_samples
            .front()
            .is_some_and(|(at, _)| now - at > DELAY_AVERAGE_WINDOW_MS)
        {
            self.delay_samples.pop_front();
        }
        (!self.delay_samples.is_empty()).then(|| {
            self.delay_samples
                .iter()
                .map(|(_, delay)| delay)
                .sum::<f64>()
                / self.delay_samples.len() as f64
        })
    }

    pub(super) fn update_live_metrics(&mut self) {
        let now = self.now();
        let delay = self.live_delay();
        self.rolling_window.observe(delay.unwrap_or(f64::NAN), now);
        let average = self.rolling_delay_average(delay, now);
        let formatted = format_delay(delay);
        let display = if delay.is_some() {
            format!("{formatted} ({})", format_delay(average))
        } else {
            formatted
        };
        text(&self.elements.delay, &display);
        if self.source_ready {
            let badge = if delay.is_some() {
                format!("{display} delay")
            } else {
                "Live edge".into()
            };
            text(&self.elements.latency_badge, &badge);
        }
        toggle_class(
            &self.elements.live,
            "behind",
            delay.is_some_and(|delay| delay > self.max_latency()),
        );
        self.hold_live_edge();
        if self.mode != Mode::Pcm {
            self.update_timeline();
            self.update_picture();
        }
        self.publish_latency_snapshot();
    }

    pub(super) fn update_picture(&self) {
        let video = &self.elements.video;
        let width = video.video_width();
        let height = video.video_height();
        if width == 0 || height == 0 {
            if video.ready_state() >= HtmlMediaElement::HAVE_METADATA {
                self.show_audio_picture();
            }
            return;
        }
        self.set_media_type("video");
        let quality = match height {
            4320.. => "8K".into(),
            2160.. => "4K".into(),
            1440.. => "1440p".into(),
            1080.. => "1080p".into(),
            720.. => "720p".into(),
            _ => format!("{height}p"),
        };
        text(
            &self.elements.picture,
            &format!("{quality} · {width}×{height}"),
        );
        text(&self.elements.quality, &quality);
    }
}

fn video_ranges(ranges: &web_sys::TimeRanges) -> impl DoubleEndedIterator<Item = (f64, f64)> + '_ {
    (0..ranges.length())
        .filter_map(|index| Some((ranges.start(index).ok()?, ranges.end(index).ok()?)))
}

fn finite(number: f64) -> Option<f64> {
    number.is_finite().then_some(number)
}

fn optional_number(value: Option<f64>) -> JsValue {
    value.map_or(JsValue::UNDEFINED, JsValue::from)
}

fn format_target(seconds: f64) -> String {
    if seconds < 1.0 {
        format!("{:.0} ms", seconds * 1_000.0)
    } else if seconds.fract() == 0.0 {
        format!("{seconds:.0} s")
    } else {
        format!("{seconds:.2} s")
    }
}

fn format_delay(seconds: Option<f64>) -> String {
    match seconds {
        Some(seconds) if seconds < 1.0 => format!("{:.0} ms", seconds * 1_000.0),
        Some(seconds) if seconds < 10.0 => format!("{seconds:.1} s"),
        Some(seconds) => format!("{seconds:.0} s"),
        None => "—".into(),
    }
}
