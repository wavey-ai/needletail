use chrono::DateTime;

const PROGRAM_DATE_TIME_PREFIX: &str = "#EXT-X-PROGRAM-DATE-TIME:";
const PART_PREFIX: &str = "#EXT-X-PART:";
const SEGMENT_PREFIX: &str = "#EXTINF:";

fn part_duration_seconds(attributes: &str) -> Option<f64> {
    let duration: f64 = attributes
        .split(',')
        .find_map(|attribute| attribute.strip_prefix("DURATION="))?
        .parse()
        .ok()?;
    (duration.is_finite() && duration >= 0.0).then_some(duration)
}

pub fn live_playlist_edge_unix_ms(playlist: &str) -> Option<f64> {
    let mut start_unix_ms = None;
    let mut completed_seconds = 0.0;
    let mut pending_part_seconds = 0.0;

    for line in playlist.lines().map(str::trim) {
        if let Some(program_date_time) = line.strip_prefix(PROGRAM_DATE_TIME_PREFIX) {
            if start_unix_ms.is_none() {
                start_unix_ms = DateTime::parse_from_rfc3339(program_date_time.trim())
                    .ok()
                    .map(|time| time.timestamp_millis() as f64);
            }
        } else if let Some(attributes) = line.strip_prefix(PART_PREFIX) {
            if let Some(duration) = part_duration_seconds(attributes) {
                pending_part_seconds += duration;
            }
        } else if let Some(segment) = line.strip_prefix(SEGMENT_PREFIX) {
            let duration = segment.split(',').next().unwrap_or_default().trim();
            let duration = if duration.is_empty() {
                Ok(0.0)
            } else {
                duration.parse::<f64>()
            };
            if let Ok(duration) = duration {
                if duration.is_finite() && duration >= 0.0 {
                    completed_seconds += duration;
                    pending_part_seconds = 0.0;
                }
            }
        }
    }

    start_unix_ms.map(|start| start + (completed_seconds + pending_part_seconds) * 1_000.0)
}

pub fn live_playlist_is_stale(playlist: &str, now_ms: f64, maximum_age_ms: f64) -> bool {
    live_playlist_edge_unix_ms(playlist)
        .is_some_and(|edge_ms| edge_ms.is_finite() && now_ms - edge_ms > maximum_age_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_segments_supersede_their_parts() {
        let playlist = concat!(
            "#EXTM3U\r\n",
            "#EXT-X-PROGRAM-DATE-TIME:1970-01-01T01:00:00.125+01:00\n",
            "#EXT-X-PART:DURATION=0.250,URI=\"part0.mp4\"\n",
            "#EXTINF:1.000,\n",
            "segment0.mp4\n",
            "#EXT-X-PART:URI=\"part1.mp4\",DURATION=0.125\n",
        );
        assert_eq!(live_playlist_edge_unix_ms(playlist), Some(1_250.0));
        assert!(!live_playlist_is_stale(playlist, 6_250.0, 5_000.0));
        assert!(live_playlist_is_stale(playlist, 6_251.0, 5_000.0));
        assert!(!live_playlist_is_stale("#EXTM3U\n", 6_251.0, 5_000.0));
    }
}
