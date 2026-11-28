const OPUS_MASTER_CODEC_MIME_TYPE: &str = "audio/mp4; codecs=\"opus\"";
const OPUS_SAMPLE_ENTRY_MIME_TYPE: &str = "audio/mp4; codecs=\"Opus\"";

/// Select the HLS source the browser's native media pipeline can decode.
/// Some native HLS implementations reject the lowercase master codec token
/// despite supporting the `Opus` sample entry in the initialization segment.
pub fn select_native_playlist_url<'a>(
    audio_format: &str,
    master: &'a str,
    media: &'a str,
    mut can_play_type: impl FnMut(&str) -> bool,
) -> &'a str {
    if audio_format != "opus" {
        return master;
    }
    let master_codec_supported = can_play_type(OPUS_MASTER_CODEC_MIME_TYPE);
    let sample_entry_supported = can_play_type(OPUS_SAMPLE_ENTRY_MIME_TYPE);
    if sample_entry_supported && !master_codec_supported {
        media
    } else {
        master
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_falls_back_only_when_the_sample_entry_is_supported() {
        let mut queries = Vec::new();
        let url = select_native_playlist_url("opus", "master", "media", |mime| {
            queries.push(mime.to_owned());
            mime == OPUS_SAMPLE_ENTRY_MIME_TYPE
        });
        assert_eq!(url, "media");
        assert_eq!(
            queries,
            [OPUS_MASTER_CODEC_MIME_TYPE, OPUS_SAMPLE_ENTRY_MIME_TYPE]
        );
        assert_eq!(
            select_native_playlist_url("opus", "master", "media", |_| true),
            "master"
        );
        assert_eq!(
            select_native_playlist_url("flac", "master", "media", |_| unreachable!()),
            "master"
        );
    }
}
