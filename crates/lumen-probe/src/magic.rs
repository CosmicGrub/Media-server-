//! Content sniffing — `docs/12` §1 Rule 1: **the file extension is a hint, never a decision.**
//!
//! A `.mkv` that is really an MP4 plays. A `.mp4` that is really Matroska plays. A file named
//! `movie` plays. A file named `movie.txt` plays. The extension only reorders equally-scored
//! candidates; it can never introduce or eliminate one.

use lumen_model::Container;

/// How strongly the bytes identify a container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Confidence {
    /// Extension-only guess with no supporting bytes. Always tried last.
    Weak,
    /// A signature matched, but at a variable offset or with a short pattern that collides.
    Probable,
    /// An unambiguous magic sequence at a known offset.
    Certain,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub container: Container,
    pub confidence: Confidence,
    /// Why this candidate was proposed, for the diagnostics bundle.
    pub evidence: &'static str,
}

/// Signatures anchored at offset 0.
///
/// Deliberately excluded: `#EXTM3U`. An M3U/HLS playlist is a text manifest that *names* other media
/// files — it never demuxes as anything, let alone as the Matroska this table used to (wrongly) claim.
/// There is no `Container` variant that fits a manifest, and inventing one just to give this signature
/// somewhere to point would mean threading "does not apply" through every table that assumes a
/// `Container` is directly demuxable (carriage rules, remux preference, the fidelity ladder's codec
/// search). Recognizing `#EXTM3U` as *not a container* is a separate, smaller feature than this
/// crate's job today; until it exists, a playlist correctly gets no confident container candidate
/// rather than an actively wrong one.
const AT_ZERO: &[(&[u8], Container, &str)] = &[
    (&[0x1A, 0x45, 0xDF, 0xA3], Container::Matroska, "EBML header"),
    // RIFF is deliberately not listed here: its form type (offset 8..12) decides AVI vs.
    // everything else RIFF-based (WAV chief among them), and is handled below instead -- the same
    // reason the EBML DocType is checked separately rather than folded into this flat table.
    (b"OggS", Container::Ogg, "Ogg page"),
    (b"FLV\x01", Container::Flv, "FLV header"),
    (&[0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11], Container::Asf, "ASF GUID"),
    (&[0x00, 0x00, 0x01, 0xBA], Container::MpegPs, "MPEG-PS pack header"),
    (&[0x00, 0x00, 0x01, 0xB3], Container::RawElementaryStream, "MPEG-2 sequence header"),
    (&[0x00, 0x00, 0x00, 0x01], Container::RawElementaryStream, "AnnexB start code"),
    (&[0x00, 0x00, 0x01], Container::RawElementaryStream, "AnnexB 3-byte start code"),
    (b"\x1FVP8", Container::WebM, "IVF/VP8"),
    (b"DKIF", Container::WebM, "IVF"),
    (b"\xFF\xD8\xFF", Container::RawElementaryStream, "JPEG"),
    (b"ID3", Container::RawElementaryStream, "ID3-tagged elementary stream"),
    (b"fLaC", Container::RawElementaryStream, "FLAC stream"),
    (b"\x0BwvpK", Container::RawElementaryStream, "WavPack"),
    (b"MAC ", Container::RawElementaryStream, "Monkey's Audio"),
    (b"DSD ", Container::RawElementaryStream, "DSF"),
    (b"FRM8", Container::RawElementaryStream, "DFF"),
];

/// ISOBMFF `ftyp` brands that identify a *specific* flavour worth distinguishing.
const FRAGMENTED_BRANDS: &[&[u8; 4]] =
    &[b"dash", b"cmfc", b"cmf2", b"msdh", b"msix", b"iso5", b"iso6"];

/// MPEG-TS packet size variants: 188 bare, 192 with a 4-byte M2TS timecode prefix, 204 with FEC.
const TS_PACKET_SIZES: [usize; 3] = [188, 192, 204];

/// Identify candidate containers from the leading bytes, best first.
///
/// Never returns an empty list: the last resort is always a raw elementary stream, because
/// guarantee **G2** forbids "unsupported format" (`docs/11` §1).
pub fn sniff(head: &[u8]) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();

    // ISOBMFF is checked before the offset-0 table: `ftyp` sits at offset 4, and a QuickTime file
    // may legally have no `ftyp` at all (`docs/12` §3.5), so it needs bespoke handling.
    if let Some(c) = sniff_isobmff(head) {
        out.push(c);
    }

    // The EBML magic is shared by Matroska and WebM; only the `DocType` in the header separates
    // them, and it sits within the first few dozen bytes. The distinction is not cosmetic: a browser
    // opens WebM and cannot open Matroska, so calling every `.webm` Matroska reports a remux that is
    // not needed on the one endpoint where it would be expensive.
    if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3])
        && crate::ebml::analyze(head).is_some_and(|l| l.is_webm_doctype())
    {
        push_unique(&mut out, Container::WebM, Confidence::Certain, "EBML header, DocType webm");
    }

    for (sig, container, evidence) in AT_ZERO {
        if head.starts_with(sig) {
            let confidence =
                if sig.len() >= 4 { Confidence::Certain } else { Confidence::Probable };
            push_unique(&mut out, *container, confidence, evidence);
        }
    }

    if let Some(c) = sniff_mpegts(head) {
        push_unique(&mut out, c.container, c.confidence, c.evidence);
    }

    // RIFF needs its form type to distinguish AVI from everything else RIFF-based (chiefly WAV).
    // Previously "RIFF" alone sat in `AT_ZERO` mapped straight to `Avi` at `Certain`, so this check
    // never actually changed which candidate won for a WAV file -- `Avi`/`Certain` had already been
    // pushed and outranked the `Probable` fallback added here. Handling RIFF only here, once, fixes
    // that: a `.wav` file no longer reports itself as AVI.
    if head.starts_with(b"RIFF") {
        if head.len() >= 12 && &head[8..12] == b"AVI " {
            push_unique(&mut out, Container::Avi, Confidence::Certain, "RIFF, AVI form type");
        } else if head.len() >= 12 {
            push_unique(
                &mut out,
                Container::RawElementaryStream,
                Confidence::Probable,
                "RIFF but not AVI (WAV or other)",
            );
        } else {
            // Too short to see the form type at all. Still worth a low-confidence guess rather than
            // none: most RIFF files a media library holds are AVI.
            push_unique(&mut out, Container::Avi, Confidence::Probable, "RIFF, form type unknown");
        }
    }

    // Guarantee G2: something is always attempted. A headerless elementary stream is the universal
    // last resort (recovery rung 5).
    push_unique(
        &mut out,
        Container::RawElementaryStream,
        Confidence::Weak,
        "fallback: probe as a headerless elementary stream",
    );

    // Strongest evidence first. `sort_by_key` with `Reverse` rather than a hand-written comparator:
    // both are stable sorts, so candidates of equal confidence keep the order they were pushed in,
    // which is what makes the first ISOBMFF hit win over a later offset-0 match.
    out.sort_by_key(|c| std::cmp::Reverse(c.confidence));
    out
}

fn push_unique(
    out: &mut Vec<Candidate>,
    container: Container,
    confidence: Confidence,
    evidence: &'static str,
) {
    if out.iter().any(|c| c.container == container) {
        return;
    }
    out.push(Candidate { container, confidence, evidence });
}

fn sniff_isobmff(head: &[u8]) -> Option<Candidate> {
    if head.len() < 12 {
        return None;
    }
    // A top-level box whose type is one of the ISOBMFF set. `ftyp` is the normal case; `styp`
    // appears on a bare DASH/CMAF media segment; `moov`/`mdat`/`free`/`skip`/`wide` appear on
    // QuickTime files with no `ftyp` and on files whose header was stripped.
    let box_type = &head[4..8];
    let is_isobmff_box = matches!(
        box_type,
        b"ftyp" | b"styp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide" | b"pnot" | b"moof"
    );
    if !is_isobmff_box {
        return None;
    }

    if box_type == b"ftyp" || box_type == b"styp" {
        let brand = &head[8..12];
        if brand == b"qt  " {
            return Some(Candidate {
                container: Container::Mp4,
                confidence: Confidence::Certain,
                evidence: "ISOBMFF ftyp, QuickTime brand",
            });
        }
        // Compatible brands live from offset 16 onward, up to this box's own declared end -- not
        // just wherever `head` happens to run out. Without the box-size bound, a small `ftyp` box
        // (one with few or no compatible brands) immediately followed by the next top-level box in
        // the same read buffer would have that *next* box's leading bytes scanned as if they were
        // this one's compatible-brand list, a coincidental 4-byte match away from mislabelling an
        // ordinary MP4 as fragmented. `0` is ISOBMFF's own "box extends to EOF" convention, which
        // `head`'s own length is already the least upper bound for.
        let box_size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let box_end = if box_size == 0 { head.len() } else { box_size.min(head.len()) };
        let compatible = head.get(16..box_end).unwrap_or(&[]);
        let fragmented = FRAGMENTED_BRANDS.iter().any(|b| brand == b.as_slice())
            || box_type == b"styp"
            || compatible
                .chunks_exact(4)
                .take(8)
                .any(|c| FRAGMENTED_BRANDS.iter().any(|b| c == b.as_slice()));
        return Some(Candidate {
            container: if fragmented { Container::FragmentedMp4 } else { Container::Mp4 },
            confidence: Confidence::Certain,
            evidence: if fragmented {
                "ISOBMFF ftyp/styp, fragmented brand"
            } else {
                "ISOBMFF ftyp"
            },
        });
    }

    // ISOBMFF's 64-bit `largesize` extension (`docs/12-container-conformance.md` line 173,
    // "Required") marks a top-level box whose size exceeds 4 GiB by writing exactly `1` in the
    // 4-byte size field, with the real size following as an 8-byte big-endian value. Those same
    // 4 bytes (`00 00 00 01`) are also `AT_ZERO`'s AnnexB start-code signature, scored `Certain`.
    // Left at `Probable`, this candidate always loses that coincidental byte match, so a largesize
    // `mdat` (the common case for >4GiB camera-original footage) gets misidentified as an
    // unplayable raw elementary stream. The box-type match above already rules out a real AnnexB
    // stream at this offset, so the pairing is just as unambiguous — call it `Certain` too, and the
    // stable sort in `sniff` keeps this candidate (pushed first) ahead of the coincidental one.
    let is_largesize = head[0..4] == [0x00, 0x00, 0x00, 0x01];

    Some(Candidate {
        container: Container::Mp4,
        confidence: if is_largesize { Confidence::Certain } else { Confidence::Probable },
        evidence: if is_largesize {
            "ISOBMFF top-level box, 64-bit largesize"
        } else {
            "ISOBMFF top-level box, no ftyp"
        },
    })
}

/// MPEG-TS has no magic sequence — it is identified by the 0x47 sync byte recurring at a fixed
/// stride. Real captures start mid-stream, so the search is offset-tolerant.
fn sniff_mpegts(head: &[u8]) -> Option<Candidate> {
    for size in TS_PACKET_SIZES {
        for start in 0..size.min(head.len()) {
            if head.get(start) != Some(&0x47) {
                continue;
            }
            let syncs = (0..8)
                .filter_map(|i| head.get(start + i * size))
                .take_while(|b| **b == 0x47)
                .count();
            // Four consecutive syncs at a fixed stride is far beyond coincidence.
            if syncs >= 4 {
                return Some(Candidate {
                    container: Container::MpegTs,
                    confidence: if start == 0 { Confidence::Certain } else { Confidence::Probable },
                    evidence: "MPEG-TS sync bytes at a fixed stride",
                });
            }
        }
    }
    None
}

/// Reorder equally-confident candidates so the extension's implication is tried first.
///
/// This is the *only* influence an extension has. It cannot add a candidate, remove one, or promote
/// a weak match above a strong one — otherwise a mislabelled file becomes unplayable, which is
/// exactly the failure Rule 1 exists to prevent.
pub fn rank_with_extension(candidates: &mut [Candidate], extension: Option<&str>) {
    let Some(ext) = extension else { return };
    let implied = container_for_extension(&ext.to_ascii_lowercase());
    let Some(implied) = implied else { return };
    candidates.sort_by(|a, b| {
        b.confidence
            .cmp(&a.confidence)
            .then_with(|| (b.container == implied).cmp(&(a.container == implied)))
    });
}

/// What an extension *suggests*. Advisory only.
pub fn container_for_extension(ext: &str) -> Option<Container> {
    Some(match ext.trim_start_matches('.') {
        "mkv" | "mka" | "mks" | "mk3d" => Container::Matroska,
        "webm" => Container::WebM,
        "mp4" | "m4v" | "m4a" | "m4b" | "m4r" | "mp4v" | "mov" | "qt" | "3gp" | "3g2" => {
            Container::Mp4
        }
        "m4s" | "cmfv" | "cmfa" => Container::FragmentedMp4,
        "ts" | "m2ts" | "mts" | "m2t" | "tp" | "tsv" => Container::MpegTs,
        "mpg" | "mpeg" | "vob" | "evo" | "mod" | "tod" => Container::MpegPs,
        "avi" | "divx" => Container::Avi,
        "wmv" | "wma" | "asf" => Container::Asf,
        "flv" | "f4v" => Container::Flv,
        "ogg" | "ogv" | "oga" | "opus" | "spx" | "ogm" => Container::Ogg,
        "iso" => Container::DiscStructure,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn best(head: &[u8]) -> Container {
        sniff(head)[0].container
    }

    /// An EBML header carrying `DocType`, which is the only thing separating WebM from Matroska.
    fn ebml_header(doctype: &str) -> Vec<u8> {
        let mut children = vec![0x42, 0x82, 0x80 | doctype.len() as u8];
        children.extend_from_slice(doctype.as_bytes());
        let mut head = vec![0x1A, 0x45, 0xDF, 0xA3, 0x80 | children.len() as u8];
        head.extend_from_slice(&children);
        head
    }

    #[test]
    fn webm_is_distinguished_from_matroska_by_its_doctype() {
        // Not cosmetic: a browser opens WebM and cannot open Matroska, so conflating the two makes
        // every `.webm` in a library look like it needs a remux on the one endpoint where a remux is
        // expensive. Matroska stays on the list, because its demuxer does read WebM.
        let webm = sniff(&ebml_header("webm"));
        assert_eq!(webm[0].container, Container::WebM);
        assert_eq!(webm[0].confidence, Confidence::Certain);
        assert!(webm.iter().any(|c| c.container == Container::Matroska));

        assert_eq!(best(&ebml_header("matroska")), Container::Matroska);
        // A header too short to carry a DocType is Matroska, which is what the demuxer will try.
        assert_eq!(best(&[0x1A, 0x45, 0xDF, 0xA3, 0x00]), Container::Matroska);
    }

    #[test]
    fn matroska_identified_by_ebml_magic() {
        let mut head = vec![0x1A, 0x45, 0xDF, 0xA3];
        head.extend_from_slice(&[0u8; 64]);
        assert_eq!(best(&head), Container::Matroska);
        assert_eq!(sniff(&head)[0].confidence, Confidence::Certain);
    }

    #[test]
    fn isobmff_identified_by_ftyp_at_offset_four() {
        let mut head = vec![0, 0, 0, 0x18];
        head.extend_from_slice(b"ftypisom");
        head.extend_from_slice(b"\0\0\x02\0isomiso2avc1mp41");
        assert_eq!(best(&head), Container::Mp4);
    }

    #[test]
    fn fragmented_mp4_distinguished_from_plain_mp4() {
        let mut head = vec![0, 0, 0, 0x18];
        head.extend_from_slice(b"ftypdash");
        head.extend_from_slice(b"\0\0\0\0dashiso6mp41");
        assert_eq!(best(&head), Container::FragmentedMp4);

        // A bare DASH media segment starts with `styp`, not `ftyp`.
        let mut seg = vec![0, 0, 0, 0x18];
        seg.extend_from_slice(b"stypmsdh");
        seg.extend_from_slice(&[0u8; 16]);
        assert_eq!(best(&seg), Container::FragmentedMp4);
    }

    #[test]
    fn the_compatible_brand_scan_never_reads_past_this_boxs_own_declared_end() {
        // A 20-byte ftyp box (size+type+major_brand+minor_version+one compatible brand, "mp41",
        // itself not fragmented) immediately followed in the same read buffer by four bytes that
        // happen to spell a fragmented brand, "iso6" -- standing in for whatever actually comes
        // next (the following top-level box's own size field, say). Scanning past this box's own
        // declared end would read those four bytes as if they were one more of its compatible
        // brands and mislabel an ordinary MP4 as fragmented over a coincidental 4-byte match.
        let mut head = vec![0, 0, 0, 20];
        head.extend_from_slice(b"ftypisom");
        head.extend_from_slice(b"\0\0\0\0mp41");
        head.extend_from_slice(b"iso6");
        assert_eq!(best(&head), Container::Mp4);
    }

    #[test]
    fn a_compatible_brand_within_this_boxs_own_bounds_is_still_found() {
        // The same shape as above, except the fragmented brand sits inside the box's own declared
        // size (24 bytes, covering both compatible-brand slots) -- the bound must not cut this one
        // off either.
        let mut head = vec![0, 0, 0, 24];
        head.extend_from_slice(b"ftypisom");
        head.extend_from_slice(b"\0\0\0\0mp41iso6");
        assert_eq!(best(&head), Container::FragmentedMp4);
    }

    #[test]
    fn quicktime_without_ftyp_is_still_recognised() {
        // docs/12 §3.5: many QuickTime files have no ftyp. Refusing them is a compatibility failure.
        let mut head = vec![0, 0, 0x10, 0x00];
        head.extend_from_slice(b"moov");
        head.extend_from_slice(&[0u8; 32]);
        assert_eq!(best(&head), Container::Mp4);
    }

    #[test]
    fn mpegts_recognised_at_all_three_packet_sizes() {
        for size in TS_PACKET_SIZES {
            let mut head = vec![0u8; size * 8];
            for i in 0..8 {
                head[i * size] = 0x47;
            }
            assert_eq!(best(&head), Container::MpegTs, "packet size {size}");
        }
    }

    #[test]
    fn mpegts_recognised_when_the_capture_starts_mid_packet() {
        // Partial captures from a tuner routinely begin mid-packet.
        let mut head = vec![0xAAu8; 188 * 9];
        for i in 0..8 {
            head[57 + i * 188] = 0x47;
        }
        let c = &sniff(&head)[0];
        assert_eq!(c.container, Container::MpegTs);
        assert_eq!(c.confidence, Confidence::Probable, "offset match is probable, not certain");
    }

    #[test]
    fn a_single_stray_sync_byte_is_not_mpegts() {
        let mut head = vec![0u8; 2048];
        head[100] = 0x47;
        assert_ne!(best(&head), Container::MpegTs);
    }

    #[test]
    fn a_truncated_ftyp_header_does_not_panic() {
        // Found by `truncation_at_any_offset_never_panics`: the compatible-brand list starts at
        // offset 16, but a 12-byte header is already enough to identify ISOBMFF. Indexing blindly
        // crashed the probe on any 12-15 byte file — a denial of service on a watched folder.
        for len in 8..24 {
            let mut head = vec![0, 0, 0, 0x18];
            head.extend_from_slice(b"ftypisom");
            head.extend_from_slice(b"\0\0\x02\0dashiso6");
            head.truncate(len);
            let _ = sniff(&head);
        }
    }

    #[test]
    fn sniff_never_returns_empty_even_for_garbage() {
        // Guarantee G2: the player never says "unsupported format".
        for head in [vec![], vec![0u8; 1], vec![0xFFu8; 512], b"this is a text file".to_vec()] {
            let got = sniff(&head);
            assert!(!got.is_empty(), "empty candidate list for {} bytes", head.len());
            assert_eq!(got.last().unwrap().container, Container::RawElementaryStream);
        }
    }

    #[test]
    fn extension_cannot_override_content() {
        // The headline case from docs/12 Rule 1: an MP4 named .mkv must play as an MP4.
        let mut head = vec![0, 0, 0, 0x18];
        head.extend_from_slice(b"ftypisom");
        head.extend_from_slice(&[0u8; 16]);
        let mut got = sniff(&head);
        rank_with_extension(&mut got, Some("mkv"));
        assert_eq!(got[0].container, Container::Mp4, "content must win over extension");
    }

    #[test]
    fn extension_only_reorders_within_a_confidence_level() {
        // Two Probable candidates: the extension picks between them, and cannot promote a Weak one.
        let mut got = vec![
            Candidate {
                container: Container::Avi,
                confidence: Confidence::Probable,
                evidence: "a",
            },
            Candidate {
                container: Container::Asf,
                confidence: Confidence::Probable,
                evidence: "b",
            },
            Candidate {
                container: Container::Matroska,
                confidence: Confidence::Certain,
                evidence: "c",
            },
        ];
        rank_with_extension(&mut got, Some("wmv"));
        assert_eq!(got[0].container, Container::Matroska, "Certain still leads");
        assert_eq!(got[1].container, Container::Asf, "extension reorders the Probable pair");
    }

    #[test]
    fn unknown_extension_is_harmless() {
        let mut head = vec![0x1A, 0x45, 0xDF, 0xA3];
        head.extend_from_slice(&[0u8; 32]);
        let mut got = sniff(&head);
        let before = got.clone();
        rank_with_extension(&mut got, Some("xyzzy"));
        assert_eq!(got, before);
        rank_with_extension(&mut got, None);
        assert_eq!(got, before);
    }

    #[test]
    fn no_extension_at_all_still_probes() {
        assert_eq!(container_for_extension("nonsense"), None);
        let mut head = vec![0x1A, 0x45, 0xDF, 0xA3];
        head.extend_from_slice(&[0u8; 32]);
        assert_eq!(best(&head), Container::Matroska);
    }

    #[test]
    fn riff_avi_is_identified_at_certain_confidence() {
        let mut head = b"RIFF".to_vec();
        head.extend_from_slice(&[0u8; 4]); // chunk size, not inspected
        head.extend_from_slice(b"AVI ");
        let c = &sniff(&head)[0];
        assert_eq!(c.container, Container::Avi);
        assert_eq!(c.confidence, Confidence::Certain);
    }

    #[test]
    fn riff_wav_is_not_reported_as_avi() {
        // Regression: `RIFF` alone used to be enough to claim `Avi` at `Certain`, so a WAV file
        // (RIFF....WAVE) outranked the dedicated non-AVI fallback and reported itself as AVI.
        let mut head = b"RIFF".to_vec();
        head.extend_from_slice(&[0u8; 4]);
        head.extend_from_slice(b"WAVE");
        assert_eq!(best(&head), Container::RawElementaryStream);
        assert!(
            sniff(&head).iter().all(|c| c.container != Container::Avi),
            "a WAV file must never be offered as AVI at any confidence"
        );
    }

    #[test]
    fn a_riff_header_too_short_to_show_the_form_type_still_guesses_avi_weakly() {
        let head = b"RIFF".to_vec();
        let c = &sniff(&head)[0];
        assert_eq!(c.container, Container::Avi);
        assert_eq!(c.confidence, Confidence::Probable, "unconfirmed, so not Certain");
    }

    #[test]
    fn every_at_zero_signature_is_identified() {
        // Locks in every entry of the offset-0 signature table, not just the ones exercised
        // incidentally by other tests.
        let cases: &[(&[u8], Container)] = &[
            (b"OggS", Container::Ogg),
            (b"FLV\x01", Container::Flv),
            (&[0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11], Container::Asf),
            (&[0x00, 0x00, 0x01, 0xBA], Container::MpegPs),
            (&[0x00, 0x00, 0x01, 0xB3], Container::RawElementaryStream),
            (&[0x00, 0x00, 0x00, 0x01], Container::RawElementaryStream),
            (&[0x00, 0x00, 0x01, 0x09], Container::RawElementaryStream), // 3-byte AnnexB start code
            (b"\x1FVP8", Container::WebM),
            (b"DKIF", Container::WebM),
            (b"\xFF\xD8\xFF\xE0", Container::RawElementaryStream), // JPEG/JFIF
            (b"ID3\x04", Container::RawElementaryStream),
            (b"fLaC", Container::RawElementaryStream),
            (b"\x0BwvpK", Container::RawElementaryStream),
            (b"MAC ", Container::RawElementaryStream),
            (b"DSD ", Container::RawElementaryStream),
            (b"FRM8", Container::RawElementaryStream),
        ];
        for (sig, expected) in cases {
            let mut head = sig.to_vec();
            head.extend_from_slice(&[0u8; 32]);
            assert_eq!(best(&head), *expected, "signature {sig:02x?}");
        }
    }

    #[test]
    fn short_signatures_are_probable_not_certain() {
        // Sub-4-byte signatures collide too easily to call `Certain` -- e.g. the 3-byte AnnexB start
        // code is a valid prefix of many unrelated byte sequences.
        let mut head = vec![0x00, 0x00, 0x01, 0x09];
        head.extend_from_slice(&[0u8; 16]);
        let c = &sniff(&head)[0];
        assert_eq!(c.container, Container::RawElementaryStream);
        assert_eq!(c.confidence, Confidence::Probable);
    }

    #[test]
    fn largesize_mdat_is_recognised_as_mp4_not_annexb() {
        // docs/12-container-conformance.md line 173 requires supporting the 64-bit `largesize`
        // extension: a top-level box over 4 GiB (routine for >4GiB camera-original 4K/8K footage
        // with "fast start" disabled) encodes its size as the 4-byte marker `00 00 00 01` followed
        // by the real 8-byte size. Those same 4 bytes are also the AnnexB start-code signature at
        // `Certain` confidence; this must not let a raw-elementary-stream guess win over the MP4
        // that the box type (`mdat`) plainly is.
        let mut head = vec![0x00, 0x00, 0x00, 0x01];
        head.extend_from_slice(b"mdat");
        head.extend_from_slice(&0x1_0000_0010u64.to_be_bytes()); // >4GiB real size
        head.extend_from_slice(&[0u8; 16]);

        let candidates = sniff(&head);
        assert_eq!(
            candidates[0].container,
            Container::Mp4,
            "a largesize mdat must win over the coincidental AnnexB byte match, got {candidates:?}"
        );
        assert_eq!(candidates[0].confidence, Confidence::Certain);

        // Even when misleadingly named, content still wins over extension (docs/12 Rule 1) — and
        // here content and extension agree anyway.
        let mut got = candidates;
        rank_with_extension(&mut got, Some("mp4"));
        assert_eq!(got[0].container, Container::Mp4);
    }

    #[test]
    fn quicktime_brand_is_recognised_as_plain_mp4_not_fragmented() {
        let mut head = vec![0, 0, 0, 0x14];
        head.extend_from_slice(b"ftypqt  ");
        head.extend_from_slice(&[0u8; 8]);
        assert_eq!(best(&head), Container::Mp4);
    }
}
