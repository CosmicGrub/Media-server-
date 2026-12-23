//! Small, hand-rolled HTTP helpers shared by every plain-text request parser in this crate --
//! `dlna.rs`'s SOAP/streaming server and `remote/server/http.rs`'s file-streaming server. Both speak
//! the same tiny HTTP subset (one request per connection, `GET`/`HEAD` or a POSTed SOAP body, a
//! `Range` header for seeking) against completely different transports (plain `TcpStream` vs. a TLS
//! stream), which is why they are two servers rather than one -- but the parsing rules themselves
//! (`%XX` escapes, `bytes=START-END`, a container to a MIME type) do not depend on the transport at
//! all, and used to be copied between the two rather than shared, with nothing to stop them drifting.

use lumen_model::Container;

/// A precise `Content-Type` from the container this file was scanned as; falls back to a small
/// extension-based guess for audio, then the generic octet-stream a player treats as "just try it" --
/// the same "never refuse, degrade honestly" posture the rest of this codebase already takes rather
/// than rejecting a file this server has already agreed, via `contain_within_library`, to serve.
pub(crate) fn content_type_for(container: Option<Container>, ext: Option<&str>) -> &'static str {
    match container {
        Some(Container::Matroska) => "video/x-matroska",
        Some(Container::WebM) => "video/webm",
        Some(Container::Mp4 | Container::FragmentedMp4) => "video/mp4",
        Some(Container::MpegTs) => "video/mp2t",
        Some(Container::MpegPs) => "video/mpeg",
        Some(Container::Avi) => "video/x-msvideo",
        Some(Container::Asf) => "video/x-ms-asf",
        Some(Container::Flv) => "video/x-flv",
        Some(Container::Ogg) => "video/ogg",
        _ => match ext.map(str::to_ascii_lowercase).as_deref() {
            Some("mp3") => "audio/mpeg",
            Some("flac") => "audio/flac",
            Some("aac") => "audio/aac",
            Some("wav") => "audio/wav",
            Some("m4a") => "audio/mp4",
            _ => "application/octet-stream",
        },
    }
}

/// Parses `Range: bytes=START-END` -- the only form a real player sends to seek. `None` for anything
/// else this does not support: multiple ranges (comma-separated), a unit other than `bytes`, a
/// syntactically invalid range, or one wholly outside the file -- all of which the caller turns into
/// 416 rather than guessing at what was meant.
pub(crate) fn parse_range(header: &str, total_len: u64) -> Option<(u64, u64)> {
    let spec = header.strip_prefix("bytes=")?;
    if spec.contains(',') || total_len == 0 {
        return None;
    }
    let (start_s, end_s) = spec.split_once('-')?;
    let (start, end) = if start_s.is_empty() {
        // A suffix range: `bytes=-500` means the last 500 bytes.
        let suffix_len: u64 = end_s.parse().ok()?;
        (total_len.saturating_sub(suffix_len), total_len - 1)
    } else {
        let start: u64 = start_s.parse().ok()?;
        let end = if end_s.is_empty() { total_len - 1 } else { end_s.parse().ok()? };
        (start, end)
    };
    (start <= end && start < total_len).then_some((start, end.min(total_len - 1)))
}

/// Decodes `%XX` escapes. Bounded and total: a malformed escape (a stray `%`, non-hex digits, one
/// truncated at the end of the string) is passed through literally rather than panicking or dropping
/// bytes, the same "unknown is not fatal" stance every other parser in this workspace takes.
pub(crate) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decoding_handles_spaces_and_leaves_a_bad_escape_literal() {
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("no-escapes"), "no-escapes");
        assert_eq!(
            percent_decode("bad%"),
            "bad%",
            "a truncated escape passes through, not a panic"
        );
        assert_eq!(percent_decode("bad%zz"), "bad%zz", "non-hex digits pass through literally");
    }

    #[test]
    fn a_plain_and_open_ended_range_are_parsed() {
        assert_eq!(parse_range("bytes=0-499", 1000), Some((0, 499)));
        assert_eq!(parse_range("bytes=500-", 1000), Some((500, 999)), "open-ended means to EOF");
    }

    #[test]
    fn a_suffix_range_means_the_last_n_bytes_clamped_to_the_start() {
        assert_eq!(parse_range("bytes=-100", 1000), Some((900, 999)));
        // A suffix longer than the whole file is clamped to the start, not rejected.
        assert_eq!(parse_range("bytes=-5000", 1000), Some((0, 999)));
    }

    #[test]
    fn a_range_past_the_end_of_a_shrunk_file_is_clamped_not_rejected() {
        assert_eq!(parse_range("bytes=0-999999", 1000), Some((0, 999)));
    }

    #[test]
    fn invalid_ranges_are_refused_rather_than_guessed_at() {
        assert_eq!(parse_range("bytes=500-100", 1000), None, "start after end");
        assert_eq!(parse_range("bytes=1000-1500", 1000), None, "start at/past EOF");
        assert_eq!(
            parse_range("bytes=0-10,20-30", 1000),
            None,
            "multi-range is refused, not truncated"
        );
        assert_eq!(parse_range("items=0-10", 1000), None, "wrong unit");
        assert_eq!(parse_range("bytes=abc-def", 1000), None);
        assert_eq!(parse_range("bytes=0-100", 0), None, "nothing to range over in an empty file");
    }

    #[test]
    fn content_type_prefers_the_scanned_container_over_the_extension() {
        assert_eq!(content_type_for(Some(Container::Matroska), Some("mkv")), "video/x-matroska");
        assert_eq!(content_type_for(Some(Container::WebM), Some("mkv")), "video/webm");
        assert_eq!(content_type_for(None, Some("mp3")), "audio/mpeg");
        assert_eq!(content_type_for(None, Some("flac")), "audio/flac");
        assert_eq!(content_type_for(None, None), "application/octet-stream");
    }
}
