use std::collections::VecDeque;

const DEFAULT_PART_TARGET_SECONDS: f64 = 0.25;
const CLEAN_INTERVAL_MS: f64 = 30_000.0;
const INCREASE_COOLDOWN_MS: f64 = 4_000.0;
const RECOVERY_INTERVAL_MS: f64 = 10_000.0;
const LOW_BUFFER_SAMPLE_LIMIT: usize = 3;
const FETCH_SAMPLE_LIMIT: usize = 80;
const ADJUSTMENT_LIMIT: usize = 100;
const DEFAULT_ROLLING_WINDOW_MS: f64 = 30_000.0;
const MIN_STABLE_COVERAGE_MS: f64 = 8_000.0;
const MIN_STABLE_SAMPLES: usize = 8;
const ROLLING_SAMPLE_INTERVAL_MS: f64 = 250.0;

fn finite_positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

fn percentile(sorted_samples: &[f64], probability: f64) -> Option<f64> {
    let rank = (sorted_samples.len() as f64 * probability).ceil() as usize;
    sorted_samples.get(rank.saturating_sub(1)).copied()
}

#[derive(Clone, Copy)]
struct LatencySample {
    at_ms: f64,
    seconds: f64,
}

pub struct RollingLatencyWindow {
    window_ms: f64,
    samples: VecDeque<LatencySample>,
}

#[derive(Clone, Copy)]
pub struct RollingSnapshot {
    pub latency_seconds: Option<f64>,
    pub median_seconds: Option<f64>,
    pub spread_seconds: Option<f64>,
    pub sample_count: usize,
    pub coverage_seconds: f64,
    pub window_seconds: f64,
    pub phase: &'static str,
}

impl Default for RollingLatencyWindow {
    fn default() -> Self {
        Self::new(DEFAULT_ROLLING_WINDOW_MS)
    }
}

impl RollingLatencyWindow {
    pub fn new(window_ms: f64) -> Self {
        Self {
            window_ms,
            samples: VecDeque::new(),
        }
    }

    pub fn observe(&mut self, latency_seconds: f64, now_ms: f64) -> RollingSnapshot {
        self.prune(now_ms);
        if latency_seconds.is_finite() && latency_seconds >= 0.0 {
            let sample = LatencySample {
                at_ms: now_ms,
                seconds: latency_seconds,
            };
            match self.samples.back_mut() {
                Some(latest) if now_ms - latest.at_ms < ROLLING_SAMPLE_INTERVAL_MS => {
                    *latest = sample;
                }
                _ => self.samples.push_back(sample),
            }
        }
        self.snapshot(now_ms)
    }

    pub fn reset(&mut self) {
        self.samples.clear();
    }

    pub fn snapshot(&mut self, now_ms: f64) -> RollingSnapshot {
        self.prune(now_ms);
        let mut samples: Vec<_> = self.samples.iter().map(|sample| sample.seconds).collect();
        samples.sort_unstable_by(f64::total_cmp);
        let coverage_ms = self
            .samples
            .front()
            .zip(self.samples.back())
            .map_or(0.0, |(oldest, newest)| newest.at_ms - oldest.at_ms);
        let median_seconds = percentile(&samples, 0.5);
        let latency_seconds = percentile(&samples, 0.95);
        let spread_seconds = latency_seconds
            .zip(percentile(&samples, 0.05))
            .map(|(high, low)| high - low);
        let enough_history = samples.len() >= MIN_STABLE_SAMPLES
            && coverage_ms >= MIN_STABLE_COVERAGE_MS.min(self.window_ms * 0.8);
        let stable_spread = spread_seconds
            .is_some_and(|spread| spread <= 0.15_f64.max(median_seconds.unwrap_or(0.0) * 0.2));
        let phase = if !enough_history {
            "learning"
        } else if stable_spread {
            "stable"
        } else {
            "variable"
        };
        RollingSnapshot {
            latency_seconds,
            median_seconds,
            spread_seconds,
            sample_count: samples.len(),
            coverage_seconds: coverage_ms / 1_000.0,
            window_seconds: self.window_ms / 1_000.0,
            phase,
        }
    }

    fn prune(&mut self, now_ms: f64) {
        while self
            .samples
            .front()
            .is_some_and(|oldest| now_ms - oldest.at_ms > self.window_ms)
        {
            self.samples.pop_front();
        }
    }
}

pub struct StableLatencyController {
    pub target_seconds: f64,
    minimum_target_seconds: f64,
    maximum_target_seconds: f64,
    part_target_seconds: f64,
    server_floor_seconds: f64,
    fetch_samples: VecDeque<f64>,
    low_buffer_samples: usize,
    last_stall_at: f64,
    last_increase_at: f64,
    last_decrease_at: f64,
    last_adjustment_at: f64,
    adjustments: VecDeque<Adjustment>,
}

#[derive(Clone, Copy)]
pub struct Adjustment {
    pub at_ms: f64,
    pub previous: f64,
    pub target: f64,
    pub reason: &'static str,
}

pub struct ControllerSnapshot {
    pub target_seconds: f64,
    pub safe_floor_seconds: f64,
    pub part_target_seconds: f64,
    pub fetch_p95_seconds: Option<f64>,
    pub phase: &'static str,
    pub adjustments: Vec<Adjustment>,
}

#[derive(Clone, Copy)]
enum Round {
    Up,
    Down,
}

impl StableLatencyController {
    pub fn new(initial: f64, minimum: f64, maximum: f64, now_ms: f64) -> Self {
        Self {
            target_seconds: initial.max(minimum).min(maximum),
            minimum_target_seconds: minimum,
            maximum_target_seconds: maximum,
            part_target_seconds: DEFAULT_PART_TARGET_SECONDS,
            server_floor_seconds: minimum,
            fetch_samples: VecDeque::new(),
            low_buffer_samples: 0,
            last_stall_at: f64::NEG_INFINITY,
            last_increase_at: f64::NEG_INFINITY,
            last_decrease_at: now_ms,
            last_adjustment_at: now_ms,
            adjustments: VecDeque::new(),
        }
    }

    pub fn observe_server(
        &mut self,
        part_target_seconds: f64,
        part_hold_back_seconds: f64,
        now_ms: f64,
    ) -> Option<Adjustment> {
        if finite_positive(part_target_seconds) {
            self.part_target_seconds = part_target_seconds;
        }
        let advertised_floor = if finite_positive(part_hold_back_seconds) {
            part_hold_back_seconds
        } else {
            self.part_target_seconds * 3.0
        };
        self.server_floor_seconds =
            self.quantize(advertised_floor.max(self.minimum_target_seconds), Round::Up);
        if self.target_seconds < self.server_floor_seconds {
            return self.adjust(self.server_floor_seconds, "server-floor", now_ms, Round::Up);
        }
        None
    }

    pub fn observe_fetch(&mut self, duration_seconds: f64) {
        if finite_positive(duration_seconds) && duration_seconds <= 30.0 {
            self.fetch_samples.push_back(duration_seconds);
            if self.fetch_samples.len() > FETCH_SAMPLE_LIMIT {
                self.fetch_samples.pop_front();
            }
        }
    }

    pub fn note_stall(&mut self, now_ms: f64) -> Option<Adjustment> {
        self.last_stall_at = now_ms;
        self.low_buffer_samples = 0;
        if now_ms - self.last_increase_at < INCREASE_COOLDOWN_MS {
            return None;
        }
        let increase = self.part_target_seconds.max(self.target_seconds * 0.25);
        self.adjust(self.target_seconds + increase, "stall", now_ms, Round::Up)
    }

    pub fn observe_playback(
        &mut self,
        buffered_seconds: f64,
        playing: bool,
        now_ms: f64,
    ) -> Option<Adjustment> {
        if !playing || !buffered_seconds.is_finite() {
            return None;
        }
        let low_buffer_threshold =
            (self.part_target_seconds * 1.5).max((self.target_seconds * 0.4).min(1.0));
        if buffered_seconds < low_buffer_threshold {
            self.low_buffer_samples += 1;
        } else {
            self.low_buffer_samples = 0;
        }
        if self.low_buffer_samples >= LOW_BUFFER_SAMPLE_LIMIT
            && now_ms - self.last_increase_at >= INCREASE_COOLDOWN_MS
        {
            self.low_buffer_samples = 0;
            return self.adjust(
                self.target_seconds + self.part_target_seconds,
                "low-buffer",
                now_ms,
                Round::Up,
            );
        }

        let safe_floor = self.safe_floor(self.fetch_p95_seconds());
        let clean_since = self
            .last_stall_at
            .max(self.last_increase_at)
            .max(self.last_decrease_at);
        if self.target_seconds > safe_floor
            && now_ms - clean_since >= CLEAN_INTERVAL_MS
            && buffered_seconds >= self.target_seconds * 0.8
        {
            return self.adjust(
                safe_floor.max(self.target_seconds - self.part_target_seconds),
                "clean-window",
                now_ms,
                Round::Down,
            );
        }
        None
    }

    pub fn snapshot(&self, now_ms: f64) -> ControllerSnapshot {
        let clean_for_ms = (now_ms - self.last_stall_at.max(self.last_adjustment_at)).max(0.0);
        let phase = if now_ms - self.last_stall_at < RECOVERY_INTERVAL_MS {
            "recovering"
        } else if clean_for_ms >= CLEAN_INTERVAL_MS {
            "stable"
        } else {
            "learning"
        };
        let fetch_p95_seconds = self.fetch_p95_seconds();
        ControllerSnapshot {
            target_seconds: self.target_seconds,
            safe_floor_seconds: self.safe_floor(fetch_p95_seconds),
            part_target_seconds: self.part_target_seconds,
            fetch_p95_seconds,
            phase,
            adjustments: self.adjustments.iter().copied().collect(),
        }
    }

    fn fetch_p95_seconds(&self) -> Option<f64> {
        let mut samples: Vec<_> = self.fetch_samples.iter().copied().collect();
        samples.sort_unstable_by(f64::total_cmp);
        percentile(&samples, 0.95)
    }

    fn safe_floor(&self, fetch_p95_seconds: Option<f64>) -> f64 {
        self.quantize(
            self.server_floor_seconds
                .max(self.part_target_seconds * 3.0)
                .max(fetch_p95_seconds.unwrap_or(0.0) + self.part_target_seconds * 2.0),
            Round::Up,
        )
    }

    fn quantize(&self, value: f64, direction: Round) -> f64 {
        let units = value / self.part_target_seconds;
        let rounded = match direction {
            Round::Up => units.ceil(),
            Round::Down => units.floor(),
        };
        (rounded * self.part_target_seconds)
            .max(self.minimum_target_seconds)
            .min(self.maximum_target_seconds)
    }

    fn adjust(
        &mut self,
        value: f64,
        reason: &'static str,
        now_ms: f64,
        direction: Round,
    ) -> Option<Adjustment> {
        let target = self.quantize(value, direction);
        let previous = self.target_seconds;
        if (target - previous).abs() < 0.001 {
            return None;
        }
        self.target_seconds = target;
        self.last_adjustment_at = now_ms;
        if target > previous {
            self.last_increase_at = now_ms;
        } else {
            self.last_decrease_at = now_ms;
        }
        let adjustment = Adjustment {
            at_ms: now_ms,
            previous,
            target,
            reason,
        };
        self.adjustments.push_back(adjustment);
        if self.adjustments.len() > ADJUSTMENT_LIMIT {
            self.adjustments.pop_front();
        }
        Some(adjustment)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_window_reports_conservative_latency_and_prunes_history() {
        let mut window = RollingLatencyWindow::default();
        for index in 0..=12 {
            window.observe(
                0.8 + f64::from(index % 3) * 0.02,
                f64::from(index) * 1_000.0,
            );
        }

        let stable = window.snapshot(12_000.0);
        assert_eq!(stable.phase, "stable");
        assert!((stable.latency_seconds.unwrap() - 0.84).abs() < 1e-6);
        assert_eq!(stable.sample_count, 13);

        let expired = window.observe(0.75, 42_001.0);
        assert_eq!(expired.phase, "learning");
        assert_eq!(expired.latency_seconds, Some(0.75));
        assert_eq!(expired.sample_count, 1);
    }

    #[test]
    fn adaptive_target_handles_stalls_clean_windows_and_fetch_floor() {
        let mut controller = StableLatencyController::new(0.75, 0.75, 5.0, 0.0);
        assert_eq!(
            controller.observe_server(0.25, 1.0, 0.0).unwrap().target,
            1.0
        );
        assert!(controller.note_stall(500.0).is_none());
        assert_eq!(controller.note_stall(4_000.0).unwrap().target, 1.25);
        assert_eq!(controller.snapshot(4_000.0).phase, "recovering");
        assert!(controller.observe_playback(2.0, true, 33_999.0).is_none());
        assert_eq!(
            controller
                .observe_playback(2.0, true, 34_000.0)
                .unwrap()
                .target,
            1.0
        );

        for duration in [0.2, 0.3, 0.4, 0.8, 0.9] {
            controller.observe_fetch(duration);
        }
        assert_eq!(controller.snapshot(35_000.0).safe_floor_seconds, 1.5);
    }
}
