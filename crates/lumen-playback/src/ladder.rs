//! The playback decision ladder — `docs/03` §6 and `docs/13` §2–4.
//!
//! One implementation, compiled into every client *and* the server. Per ADR-0004 this is the piece
//! that must never diverge: if six clients each had their own version they would disagree, and users
//! would experience that as random transcoding.
//!
//! Invariants, asserted by the property tests in `tests/ladder_props.rs`:
//!
//! 1. The emitted plan is always playable by the capabilities it was planned against.
//! 2. The plan reaches the best tier those capabilities allow.
//! 3. Every rung rejected on the way down is recorded with a structured reason (guarantee G1).
//! 4. `TranscodePolicy::None` never silently degrades — it blocks, with an explanation.

use lumen_caps::{ClientCapabilities, TranscodePolicy};
use lumen_model::{
    AudioCodec, AudioStream, ChannelLayout, ColorPrimaries, Container, HdrFormat, Integrity,
    MasteringDisplay, MediaSource, SubtitleCodec, SubtitleStream, VideoCodec, VideoStream,
};

use crate::plan::{
    AudioPath, ContainerPlan, PlaybackPlan, Rejection, SubtitleDelivery, Tier, ToneMapRolloff,
    VideoPath, VideoTranscodeSpec,
};
use crate::reason::{BitrateCause, BurnInCause, RejectReason};

/// Which streams to play. Produced by [`crate::select`] or by explicit user choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Selection {
    pub video: Option<u32>,
    pub audio: Option<u32>,
    pub subtitle: Option<u32>,
}

struct Ctx {
    rejections: Vec<Rejection>,
}

impl Ctx {
    fn reject(&mut self, tier: Tier, reason: RejectReason) {
        self.rejections.push(Rejection { tier, reason });
    }
}

/// Plan playback of `selection` from `source` on `caps`.
///
/// Never panics and never returns a plan the client cannot execute; when nothing works it returns a
/// [`Tier::T5Blocked`] plan carrying the specific cause.
pub fn plan(source: &MediaSource, selection: Selection, caps: &ClientCapabilities) -> PlaybackPlan {
    let mut ctx = Ctx { rejections: Vec::new() };

    let video = selection.video.and_then(|i| source.video.iter().find(|s| s.index == i));
    let audio = selection.audio.and_then(|i| source.audio.iter().find(|s| s.index == i));
    let subtitle = selection.subtitle.and_then(|i| source.subtitles.iter().find(|s| s.index == i));

    if video.is_none() && audio.is_none() {
        return PlaybackPlan::blocked(RejectReason::ContainerUnsupported {
            container: source.container,
            client: caps.id.clone(),
        });
    }

    let video_path = match video {
        Some(v) => decide_video(v, source, caps, &mut ctx),
        None => VideoPath::Copy,
    };
    let audio_path = match audio {
        Some(a) => decide_audio(a, caps, &mut ctx),
        None => AudioPath::None,
    };

    let (container, video_path, audio_path) =
        decide_container(source, video, audio, video_path, audio_path, caps, &mut ctx);

    let (subtitle_delivery, video_path) =
        decide_subtitle(subtitle, container, source, video, video_path, caps, &mut ctx);

    if source.integrity == Integrity::RecoveredLossy {
        // G1 applies to damage as much as to transcoding: T4 without an explanation is silent
        // degradation. Recorded before tier derivation so the reason is present whatever else ran.
        ctx.reject(Tier::T0BitExact, RejectReason::SourceIncomplete);
    }

    let source_channels = audio.map_or(ChannelLayout::default(), |a| a.layout);
    let tier = PlaybackPlan::derive_tier(
        container,
        &video_path,
        &audio_path,
        &subtitle_delivery,
        source.integrity,
        source_channels,
    );

    if container == ContainerPlan::Unavailable {
        let mut blocked = PlaybackPlan::blocked(RejectReason::ContainerUnsupported {
            container: source.container,
            client: caps.id.clone(),
        });
        blocked.rejections = ctx.rejections;
        return blocked;
    }

    let candidate = PlaybackPlan {
        container,
        video: video_path,
        audio: audio_path,
        subtitle: subtitle_delivery,
        tier,
        rejections: ctx.rejections,
    };

    enforce_policy(candidate, caps)
}

/// `TranscodePolicy::None` must fail loudly rather than degrade silently — `docs/03` §6 rule 3.
/// The user asked for bit-exact; handing them a transcode is the failure mode the setting exists to
/// prevent.
fn enforce_policy(plan: PlaybackPlan, caps: &ClientCapabilities) -> PlaybackPlan {
    let policy = caps.policy;
    // `bit_perfect` is its own, independent constraint on the *audio* path -- "no resampling, no
    // mixing, no volume scaling; exclusive device access" -- and must be checked whatever
    // `policy.transcode` says. Only `None`/`Passthrough`/`ExclusiveBitPerfect` satisfy all of that;
    // every other path decodes, resamples, downmixes, extracts a subset of the stream, or re-encodes.
    let bit_perfect_violation = policy.bit_perfect
        && !matches!(
            plan.audio,
            AudioPath::None | AudioPath::Passthrough | AudioPath::ExclusiveBitPerfect
        );
    let violates = bit_perfect_violation
        || match policy.transcode {
            TranscodePolicy::Allowed => false,
            TranscodePolicy::AudioOnly => !plan.video.is_copy(),
            TranscodePolicy::None => !plan.is_direct() || plan.container != ContainerPlan::Original,
        };
    if !violates || plan.is_blocked() {
        return plan;
    }
    let policy_name = if policy.bit_perfect {
        "Bit-perfect"
    } else {
        match policy.transcode {
            TranscodePolicy::None => "Never transcode",
            TranscodePolicy::AudioOnly => "Never transcode video",
            TranscodePolicy::Allowed => unreachable!(),
        }
    };
    let mut blocked = PlaybackPlan::blocked(RejectReason::UserPolicy { policy: policy_name });
    // Keep everything already learned: the user needs to see *why* Direct Play was impossible, not
    // merely that their policy stopped the fallback.
    let mut rejections = plan.rejections;
    rejections.append(&mut blocked.rejections);
    blocked.rejections = rejections;
    blocked
}

fn decide_video(
    v: &VideoStream,
    source: &MediaSource,
    caps: &ClientCapabilities,
    ctx: &mut Ctx,
) -> VideoPath {
    let mut must_transcode = false;

    match caps.video_caps_for(&v.codec) {
        None => {
            ctx.reject(
                Tier::T1FullFidelity,
                RejectReason::VideoCodecUnsupported {
                    codec: v.codec.clone(),
                    profile: v.profile.clone(),
                    level: v.level,
                },
            );
            must_transcode = true;
        }
        Some(dc) => {
            if !dc.accepts_profile(v.profile.as_deref()) {
                ctx.reject(
                    Tier::T1FullFidelity,
                    RejectReason::VideoCodecUnsupported {
                        codec: v.codec.clone(),
                        profile: v.profile.clone(),
                        level: v.level,
                    },
                );
                must_transcode = true;
            }
            if !dc.accepts_level(v.level) {
                ctx.reject(
                    Tier::T1FullFidelity,
                    RejectReason::VideoCodecUnsupported {
                        codec: v.codec.clone(),
                        profile: v.profile.clone(),
                        level: v.level,
                    },
                );
                must_transcode = true;
            }
            if v.bit_depth > dc.max_bit_depth {
                ctx.reject(
                    Tier::T1FullFidelity,
                    RejectReason::BitDepthUnsupported { have: v.bit_depth, max: dc.max_bit_depth },
                );
                must_transcode = true;
            }
            if !dc.accepts_chroma(v.chroma) {
                ctx.reject(
                    Tier::T1FullFidelity,
                    RejectReason::ChromaSubsamplingUnsupported {
                        have: v.chroma,
                        max: dc.max_chroma,
                    },
                );
                must_transcode = true;
            }
            if v.width > dc.max_width || v.height > dc.max_height {
                ctx.reject(
                    Tier::T1FullFidelity,
                    RejectReason::VideoTooLarge {
                        have: (v.width, v.height),
                        max: (dc.max_width, dc.max_height),
                    },
                );
                must_transcode = true;
            }
            if let (Some(have), Some(max)) =
                (v.bitrate_bps.or(source.bitrate_bps), dc.max_bitrate_bps)
                && have > max
            {
                ctx.reject(
                    Tier::T1FullFidelity,
                    RejectReason::BitrateCeiling {
                        have_bps: have,
                        max_bps: max,
                        cause: BitrateCause::DecoderLimit,
                    },
                );
                must_transcode = true;
            }
            if !dc.hardware && v.codec.is_typically_software_only() {
                // Informational only: hardware decode is an optimisation, never a correctness gate
                // (`docs/11` §8). Recorded so the Playback Report can explain a high CPU reading.
                ctx.reject(
                    Tier::T0BitExact,
                    RejectReason::NoHardwareDecoder {
                        codec: v.codec.clone(),
                        fallback_viable: true,
                    },
                );
            }
        }
    }

    // Network headroom. Unmeasured links must not trigger rejection, or first playback on every new
    // client would needlessly transcode.
    if let (Some(measured), Some(required)) = (caps.network_bps, source.bitrate_bps)
        && required > measured
    {
        ctx.reject(
            Tier::T1FullFidelity,
            RejectReason::NetworkHeadroom { measured_bps: measured, required_bps: required },
        );
        must_transcode = true;
    }

    // HDR handling is a *render* decision, not a stream decision. A client that can tone map keeps
    // the bitstream untouched, so the tier is unaffected — but the user is still told the picture
    // was adapted for their display.
    let hdr = v.color.hdr;
    if hdr.is_hdr() && !caps.display.handles_hdr(hdr) {
        ctx.reject(Tier::T1FullFidelity, RejectReason::HdrUnsupportedByDisplay { format: hdr });
        if !caps.can_tone_map {
            must_transcode = true;
        }
    }
    if hdr.is_lossy_to_reproduce() {
        // Dolby Vision Profile 7 FEL: honest labelling, never a support claim (`docs/11` §7).
        ctx.reject(Tier::T0BitExact, RejectReason::EnhancementLayerUnsupported { format: hdr });
    }

    // Gamut coverage is a separate question from HDR *format* support: a display can support the
    // HDR10 format outright while its physical gamut still cannot show every colour a BT.2020-
    // mastered file specifies. Checked independently of HDR-ness, since wide-gamut SDR content is a
    // real (if rare) case too.
    let primaries = v.color.primaries;
    if !caps.display.handles_gamut(primaries) {
        ctx.reject(Tier::T1FullFidelity, RejectReason::GamutUnsupportedByDisplay { primaries });
        if !caps.can_tone_map {
            must_transcode = true;
        }
    }

    if !must_transcode {
        return VideoPath::Copy;
    }

    let Some(target) = pick_video_target(caps) else {
        // Nothing the client can decode is reachable. Rung 9: drop the video and keep the audio
        // rather than blocking the session outright.
        ctx.reject(
            Tier::T3Adapted,
            RejectReason::VideoCodecUnsupported {
                codec: v.codec.clone(),
                profile: v.profile.clone(),
                level: v.level,
            },
        );
        return VideoPath::Drop;
    };
    let dc = caps.video_caps_for(&target);
    VideoPath::Transcode(VideoTranscodeSpec {
        codec: target,
        max_width: dc.map_or(1920, |d| d.max_width.min(v.width.max(1))),
        max_height: dc.map_or(1080, |d| d.max_height.min(v.height.max(1))),
        max_bitrate_bps: bitrate_ceiling(caps, source.bitrate_bps),
        tone_map_to_sdr: hdr.is_hdr() && !caps.display.handles_hdr(hdr),
        tone_map_rolloff: tone_map_rolloff_for(caps, hdr, v.color.mastering),
        gamut_map: gamut_map_for(caps, primaries),
        deinterlace: v.field_order.is_interlaced(),
        burn_in_subtitles: false,
    })
}

/// Whether a forced HDR->SDR tone map is needed and, if so, how hard it must roll off highlights —
/// `None` when the display already handles `hdr` outright, so there is nothing to grade. Graded from
/// the display's `peak_luminance_nits` against the stream's own mastering peak, per
/// [`ToneMapRolloff::for_headroom`].
fn tone_map_rolloff_for(
    caps: &ClientCapabilities,
    hdr: HdrFormat,
    mastering: Option<MasteringDisplay>,
) -> Option<ToneMapRolloff> {
    if !hdr.is_hdr() || caps.display.handles_hdr(hdr) {
        return None;
    }
    Some(ToneMapRolloff::for_headroom(
        caps.display.peak_luminance_nits,
        mastering.map(|m| m.max_luminance_nits),
    ))
}

/// Whether a forced transcode must also gamut-map the picture, and to what gamut -- `None` when the
/// display's own gamut already covers `primaries` or the client can gamut map locally, so there is
/// nothing for the transcoder to do. Populating this is what makes
/// [`RejectReason::GamutUnsupportedByDisplay`]'s "the picture was gamut mapped" claim actually true
/// for the case it is forced to a server-side transcode (`docs/13` §3.2).
fn gamut_map_for(caps: &ClientCapabilities, primaries: ColorPrimaries) -> Option<ColorPrimaries> {
    if caps.display.handles_gamut(primaries) || caps.can_tone_map {
        None
    } else {
        Some(caps.display.gamut)
    }
}

/// Prefer the most efficient codec the client can actually decode, so a forced transcode costs the
/// least bitrate. Never upscale and never exceed source bitrate (`docs/13` §3.1).
///
/// Returns `None` when the client declared no decoder at all — transcoding to a codec it cannot
/// decode would produce a plan that fails on the user's device rather than at planning time.
fn pick_video_target(caps: &ClientCapabilities) -> Option<VideoCodec> {
    pick_video_target_for(caps, None)
}

/// As [`pick_video_target`], additionally constrained to what an already-chosen container can carry.
///
/// Burn-in is decided after the container is fixed, so a target picked without this constraint can
/// produce e.g. AV1-in-MPEG-TS, which no muxer will accept.
fn pick_video_target_for(
    caps: &ClientCapabilities,
    container: Option<Container>,
) -> Option<VideoCodec> {
    [VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264]
        .into_iter()
        .filter(|c| caps.video_caps_for(c).is_some())
        .find(|c| container.is_none_or(|k| k.accepts_video(c)))
}

fn bitrate_ceiling(caps: &ClientCapabilities, source_bps: Option<u64>) -> Option<u64> {
    let net = caps.network_bps.map(|n| n * 8 / 10); // leave headroom for jitter
    match (net, source_bps) {
        (Some(n), Some(s)) => Some(n.min(s)), // never exceed source
        (Some(n), None) => Some(n),
        (None, s) => s,
    }
}

/// The audio ladder from `docs/13` §4.
///
/// Ordered so that the cheapest, highest-fidelity option wins: passthrough preserves objects,
/// LPCM preserves every sample, core extraction reuses an original bitstream, and re-encoding is
/// last. Audio adaptation costs roughly 2% of a CPU core against a GPU for video, so the ladder
/// always spends here before it spends on video.
fn decide_audio(a: &AudioStream, caps: &ClientCapabilities, ctx: &mut Ctx) -> AudioPath {
    let sink = &caps.audio_sink;

    if sink.can_passthrough(&a.codec) {
        return AudioPath::Passthrough;
    }
    ctx.reject(
        Tier::T0BitExact,
        RejectReason::SinkLacksEncoding {
            codec: a.codec.clone(),
            sink: sink.device_name.clone(),
            sink_encodings: sink.passthrough_encodings.clone(),
        },
    );

    let channels_fit = a.layout.channels <= sink.max_pcm_channels;
    let rate_ok = sink.supports_sample_rate(a.sample_rate);

    if !channels_fit {
        ctx.reject(
            Tier::T1FullFidelity,
            RejectReason::ChannelCountUnsupported {
                have: a.layout.channels,
                max: sink.max_pcm_channels,
            },
        );
    }
    if !rate_ok {
        ctx.reject(
            Tier::T1FullFidelity,
            RejectReason::SampleRateUnsupported {
                have: a.sample_rate,
                sink: sink.device_name.clone(),
            },
        );
    }

    if channels_fit
        && rate_ok
        && a.codec.is_lossless()
        && !a.has_objects
        && sink.exclusive_available
    {
        return AudioPath::ExclusiveBitPerfect;
    }

    if channels_fit {
        return AudioPath::DecodeToLpcm {
            channels: a.layout.channels,
            sample_rate: if rate_ok { a.sample_rate } else { preferred_rate(caps, a.sample_rate) },
            resampled: !rate_ok,
            objects_lost: a.has_objects,
        };
    }

    // The sink cannot take the full channel count as PCM. Before downmixing, try the source's own
    // embedded lossy core — it is an original bitstream, so extracting it is not a re-encode.
    if let Some(core) = a.codec.extractable_core()
        && sink.can_passthrough(&core)
    {
        return AudioPath::CoreExtraction { core };
    }

    let channels = sink.deliverable_channels(a.layout);
    AudioPath::Transcode { codec: pick_audio_target(caps, channels), channels }
}

fn preferred_rate(caps: &ClientCapabilities, source_rate: u32) -> u32 {
    // Prefer a rate that is an integer relative of the source, so the resampler has the easiest job.
    let sink = &caps.audio_sink;
    let mut best = *sink.pcm_sample_rates.first().unwrap_or(&48_000);
    let mut best_related = source_rate.is_multiple_of(best) || best.is_multiple_of(source_rate);
    for &r in &sink.pcm_sample_rates {
        let related = source_rate.is_multiple_of(r) || r.is_multiple_of(source_rate);
        // Moving to a related rate from an unrelated one is always an improvement, regardless of
        // magnitude -- an unrelated `best` never earned its spot. Otherwise (both related, or both
        // unrelated) the tie-break is whichever rate sits closer to the source -- see `rate_rank`.
        let improves = match (related, best_related) {
            (true, false) => true,
            (true, true) | (false, false) => {
                rate_rank(r, source_rate) < rate_rank(best, source_rate)
            }
            (false, true) => false,
        };
        if improves {
            best = r;
            best_related = related;
        }
    }
    best
}

/// Orders a candidate rate by closeness to `source_rate`, for picking the better of two otherwise
/// equally (un)related rates -- a smaller result is better. A rate at or under the source always
/// outranks one forced above it, regardless of either one's distance: downsampling as close to the
/// source as possible loses the least; once every candidate is forced above the source, nothing is
/// lost by any of them, so the smallest -- the simplest resample -- wins instead. Without the tier
/// split, "higher is better, as long as it's `<= source`" (correct when a rate at or under the
/// source exists at all) silently flips into "higher is better, period" once every candidate on the
/// list exceeds the source, forcing needlessly more upsampling than the same list's own smallest
/// sufficient rate would have.
fn rate_rank(r: u32, source_rate: u32) -> (bool, u32) {
    if r <= source_rate { (false, source_rate - r) } else { (true, r - source_rate) }
}

/// Never jump straight to stereo AAC (`docs/13` §4.1). E-AC-3 keeps the channel count and is
/// accepted almost everywhere; AAC is the floor, not the default.
fn pick_audio_target(caps: &ClientCapabilities, channels: u8) -> AudioCodec {
    if channels > 2 {
        for candidate in [AudioCodec::EAc3, AudioCodec::Ac3] {
            if caps.audio_sink.can_passthrough(&candidate) {
                return candidate;
            }
        }
    }
    AudioCodec::Aac
}

type ContainerDecision = (ContainerPlan, VideoPath, AudioPath);

fn decide_container(
    source: &MediaSource,
    video: Option<&VideoStream>,
    audio: Option<&AudioStream>,
    video_path: VideoPath,
    audio_path: AudioPath,
    caps: &ClientCapabilities,
    ctx: &mut Ctx,
) -> ContainerDecision {
    // Work the client performs locally — decoding to LPCM, tone mapping — leaves the file untouched,
    // so Direct Play remains available. Only a server-side stream rewrite forces a container change.
    let stream_rewritten = !video_path.is_copy()
        || matches!(audio_path, AudioPath::Transcode { .. } | AudioPath::CoreExtraction { .. });

    if !stream_rewritten && caps.accepts_container(source.container) {
        return (ContainerPlan::Original, video_path, audio_path);
    }
    if !caps.accepts_container(source.container) {
        ctx.reject(
            Tier::T0BitExact,
            RejectReason::ContainerUnsupported {
                container: source.container,
                client: caps.id.clone(),
            },
        );
    }

    let out_video = match &video_path {
        VideoPath::Copy => video.map(|v| v.codec.clone()),
        VideoPath::Transcode(spec) => Some(spec.codec.clone()),
        VideoPath::Drop => None,
    };
    let out_audio = match &audio_path {
        AudioPath::Transcode { codec, .. } => Some(codec.clone()),
        AudioPath::CoreExtraction { core } => Some(core.clone()),
        AudioPath::None => None,
        // Client-side decode still ships the original compressed track inside the container.
        _ => audio.map(|a| a.codec.clone()),
    };

    // Search (video target x audio target) in preference order. Index 0 of each list is "unchanged",
    // and video is the outer loop, so the first hit is always the option that changes the least —
    // and always adapts audio before video, which is the whole point of `docs/13` §4: audio costs
    // ~2% of a core, video costs a GPU.
    let video_targets: Vec<Option<VideoCodec>> = std::iter::once(out_video.clone())
        .chain(
            [VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264]
                .into_iter()
                .filter(|c| caps.video_caps_for(c).is_some())
                .map(Some),
        )
        .collect();
    let audio_targets: Vec<Option<AudioCodec>> = std::iter::once(out_audio.clone())
        .chain([AudioCodec::EAc3, AudioCodec::Aac, AudioCodec::Opus].into_iter().map(Some))
        .collect();

    let channels = audio.map_or(2, |a| caps.audio_sink.deliverable_channels(a.layout));

    for (vi, v) in video_targets.iter().enumerate() {
        for (ai, a) in audio_targets.iter().enumerate() {
            let Some(c) = best_container(caps, v.as_ref(), a.as_ref()) else { continue };

            let new_video = if vi == 0 {
                video_path.clone()
            } else {
                let target = v.clone().expect("generated targets are always Some");
                let dc = caps.video_caps_for(&target);
                VideoPath::Transcode(VideoTranscodeSpec {
                    codec: target,
                    max_width: video
                        .map_or(1920, |x| dc.map_or(x.width, |d| d.max_width.min(x.width))),
                    max_height: video
                        .map_or(1080, |x| dc.map_or(x.height, |d| d.max_height.min(x.height))),
                    max_bitrate_bps: bitrate_ceiling(caps, source.bitrate_bps),
                    tone_map_to_sdr: video.is_some_and(|x| {
                        x.color.hdr.is_hdr() && !caps.display.handles_hdr(x.color.hdr)
                    }),
                    tone_map_rolloff: video
                        .and_then(|x| tone_map_rolloff_for(caps, x.color.hdr, x.color.mastering)),
                    gamut_map: video.and_then(|x| gamut_map_for(caps, x.color.primaries)),
                    deinterlace: video.is_some_and(|x| x.field_order.is_interlaced()),
                    burn_in_subtitles: false,
                })
            };
            let new_audio = if ai == 0 {
                audio_path.clone()
            } else {
                AudioPath::Transcode {
                    codec: a.clone().expect("generated targets are always Some"),
                    channels,
                }
            };
            return (ContainerPlan::Remux(c), new_video, new_audio);
        }
    }

    // Nothing in the client's container list can carry any codec combination we can produce. Signal
    // it rather than emitting a plan the client cannot open: an unplayable plan fails on the user's
    // TV mid-session, where a blocked plan fails at planning time with an explanation.
    ctx.reject(
        Tier::T3Adapted,
        RejectReason::ContainerUnsupported { container: source.container, client: caps.id.clone() },
    );
    (ContainerPlan::Unavailable, video_path, audio_path)
}

fn best_container(
    caps: &ClientCapabilities,
    video: Option<&VideoCodec>,
    audio: Option<&AudioCodec>,
) -> Option<Container> {
    let mut candidates: Vec<Container> = caps
        .containers
        .iter()
        .copied()
        .filter(|c| video.is_none_or(|v| c.accepts_video(v)))
        .filter(|c| audio.is_none_or(|a| c.accepts_audio(a)))
        .collect();
    candidates.sort_by_key(|c| c.remux_preference());
    candidates.first().copied()
}

/// The subtitle ladder from `docs/13` §5. Burn-in is the last resort, never the first response —
/// it destroys the text irreversibly for the session and forces a video transcode.
fn decide_subtitle(
    subtitle: Option<&SubtitleStream>,
    container: ContainerPlan,
    source: &MediaSource,
    video: Option<&VideoStream>,
    video_path: VideoPath,
    caps: &ClientCapabilities,
    ctx: &mut Ctx,
) -> (SubtitleDelivery, VideoPath) {
    let Some(s) = subtitle else {
        return (SubtitleDelivery::None, video_path);
    };

    // The *delivered* container, not the plan variant: burn-in re-encodes into whatever the client
    // will actually open, which for Direct Play is the source's own container.
    let delivered = match container {
        ContainerPlan::Original => Some(source.container),
        ContainerPlan::Remux(c) => Some(c),
        ContainerPlan::Unavailable => None,
    };

    // Captions ride inside the video elementary stream, so container rules never apply — but the
    // client must still be able to draw them. A client that cannot decode CEA-608 needs the captions
    // extracted to WebVTT server-side (`docs/13` §5), not handed captions it will silently ignore.
    if s.codec.is_in_band_caption() && !s.external && caps.subtitles.can_render(&s.codec) {
        return (SubtitleDelivery::InBand, video_path);
    }

    let target_container = match container {
        ContainerPlan::Original | ContainerPlan::Unavailable => None,
        ContainerPlan::Remux(c) => Some(c),
    };

    if caps.subtitles.can_render(&s.codec) {
        let carried = match target_container {
            None => !s.external,
            Some(c) => c.accepts_subtitle(&s.codec),
        };
        if carried {
            return (SubtitleDelivery::InBand, video_path);
        }
        if caps.subtitles.accepts_out_of_band {
            return (SubtitleDelivery::OutOfBand { as_format: s.codec.clone() }, video_path);
        }
    }

    // Not directly renderable. Text formats convert losslessly enough to be worth it; bitmap
    // formats cannot become text without OCR, which is an offline job, not a playback decision.
    if !s.codec.is_bitmap() && caps.subtitles.accepts_out_of_band {
        for target in [SubtitleCodec::WebVtt, SubtitleCodec::SubRip] {
            if caps.subtitles.can_render(&target) {
                return (SubtitleDelivery::OutOfBand { as_format: target }, video_path);
            }
        }
    }

    let why = if caps.subtitles.accepts_out_of_band {
        BurnInCause::ClientCannotRender
    } else {
        BurnInCause::NoCarriageAndNoOutOfBand
    };
    ctx.reject(
        Tier::T2Preserved,
        RejectReason::SubtitleBurnInRequired { format: s.codec.clone(), why },
    );

    let video_path = match video_path {
        VideoPath::Transcode(spec) => {
            VideoPath::Transcode(VideoTranscodeSpec { burn_in_subtitles: true, ..spec })
        }
        VideoPath::Drop => VideoPath::Drop,
        VideoPath::Copy => match pick_video_target_for(caps, delivered) {
            Some(codec) => VideoPath::Transcode(VideoTranscodeSpec {
                codec,
                // Clamp to the source: burning in subtitles must never become an upscale
                // (`docs/13` §3.1), which would cost bitrate for no picture detail.
                max_width: video.map_or(caps.display.width, |v| caps.display.width.min(v.width)),
                max_height: video
                    .map_or(caps.display.height, |v| caps.display.height.min(v.height)),
                // Same reasoning applies to bitrate, not just resolution: a burn-in re-encode must
                // never exceed what the source itself used, which `bitrate_ceiling(caps, None)`
                // silently dropped by omitting the source bitrate it exists to clamp against.
                max_bitrate_bps: bitrate_ceiling(
                    caps,
                    video.and_then(|v| v.bitrate_bps).or(source.bitrate_bps),
                ),
                tone_map_to_sdr: false,
                tone_map_rolloff: None,
                // This branch only runs when `decide_video` returned `Copy`, which only happens
                // when the display already handles the stream's gamut or the client gamut maps
                // locally -- so there is nothing for a server-side transcode to do here either.
                gamut_map: None,
                deinterlace: false,
                burn_in_subtitles: true,
            }),
            None => VideoPath::Drop,
        },
    };
    (SubtitleDelivery::BurnedIn, video_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lumen_caps::{DisplayCaps, SubtitleCaps};
    use lumen_model::{
        ChromaSubsampling, ColorInfo, ColorPrimaries, CropRect, FieldOrder, Language, Rational,
        StereoMode, StreamFlags, TelecinePattern, Transport,
    };

    /// A single HDR10 video stream mastered at `mastering_peak_nits`, on an otherwise-empty
    /// Matroska source -- enough for `plan()` to have a forced tone map to decide about.
    fn hdr_source(mastering_peak_nits: u32) -> MediaSource {
        let mut s = MediaSource::new(Container::Matroska, Transport::Local);
        s.video.push(VideoStream {
            index: 0,
            codec: VideoCodec::Hevc,
            profile: None,
            level: None,
            width: 3840,
            height: 2160,
            sample_aspect: Rational::new(1, 1),
            frame_rate: Some(Rational::new(24, 1)),
            bit_depth: 10,
            color: ColorInfo {
                primaries: ColorPrimaries::Bt2020,
                hdr: HdrFormat::Hdr10,
                mastering: Some(MasteringDisplay {
                    max_luminance_nits: mastering_peak_nits,
                    ..Default::default()
                }),
                ..ColorInfo::default()
            },
            field_order: FieldOrder::Progressive,
            stereo_mode: StereoMode::Mono,
            bitrate_bps: None,
            flags: StreamFlags::enabled(),
            crop: CropRect::default(),
            telecine: TelecinePattern::default(),
            chroma: ChromaSubsampling::default(),
        });
        s
    }

    /// A native client that cannot tone map locally, with an SDR-only display of the given peak
    /// luminance -- forces the HDR10 stream above into a server-side tone-mapped transcode.
    fn sdr_only_client(display_peak_nits: Option<u32>) -> ClientCapabilities {
        ClientCapabilities {
            can_tone_map: false,
            display: DisplayCaps {
                peak_luminance_nits: display_peak_nits,
                ..DisplayCaps::sdr_1080p()
            },
            ..ClientCapabilities::reference_native()
        }
    }

    fn transcode_spec(p: &PlaybackPlan) -> &VideoTranscodeSpec {
        match &p.video {
            VideoPath::Transcode(spec) => spec,
            other => panic!("expected a forced tone-mapped transcode, got {other:?}"),
        }
    }

    #[test]
    fn a_dim_display_gets_a_harder_rolloff_than_a_bright_one_for_the_same_content() {
        // Same content, mastered at 1,000 nits, played on two displays that both lack the format
        // outright and can't tone map locally, differing only in how much peak luminance they have.
        let source = hdr_source(1_000);
        let selection = Selection { video: Some(0), audio: None, subtitle: None };

        let dim = plan(&source, selection, &sdr_only_client(Some(200)));
        let bright = plan(&source, selection, &sdr_only_client(Some(4_000)));

        let dim_spec = transcode_spec(&dim);
        let bright_spec = transcode_spec(&bright);
        assert!(dim_spec.tone_map_to_sdr);
        assert!(bright_spec.tone_map_to_sdr);
        assert_eq!(dim_spec.tone_map_rolloff, Some(ToneMapRolloff::Aggressive));
        assert_eq!(bright_spec.tone_map_rolloff, Some(ToneMapRolloff::Gentle));
        assert!(
            dim_spec.tone_map_rolloff > bright_spec.tone_map_rolloff,
            "the dimmer display must never be graded an easier rolloff than the brighter one"
        );
    }

    #[test]
    fn a_display_with_no_reported_peak_gets_the_hardest_rolloff() {
        // `caps.display.peak_luminance_nits` unset must not be read as "assume it's fine" -- the
        // same stance the ladder already takes on an unmeasured network link.
        let source = hdr_source(1_000);
        let selection = Selection { video: Some(0), audio: None, subtitle: None };
        let outcome = plan(&source, selection, &sdr_only_client(None));
        assert_eq!(transcode_spec(&outcome).tone_map_rolloff, Some(ToneMapRolloff::Aggressive));
    }

    #[test]
    fn no_rolloff_is_graded_when_the_display_already_handles_the_hdr_format() {
        // The reference native display supports HDR10 outright, so no tone map -- and therefore no
        // rolloff grade -- is needed at all.
        let source = hdr_source(1_000);
        let selection = Selection { video: Some(0), audio: None, subtitle: None };
        let outcome = plan(&source, selection, &ClientCapabilities::reference_native());
        assert_eq!(outcome.video, VideoPath::Copy);
    }

    #[test]
    fn preferred_rate_never_drops_an_already_related_best_for_an_unrelated_rate() {
        // A 176,400 Hz source has an exact 4:1 integer divisor (44,100 Hz) available; nothing later
        // in the sink's own rate list -- all unrelated to 176,400 -- may displace it.
        let mut caps = ClientCapabilities::reference_native();
        caps.audio_sink.pcm_sample_rates = vec![44_100, 48_000, 96_000, 192_000];
        assert_eq!(preferred_rate(&caps, 176_400), 44_100);
    }

    #[test]
    fn preferred_rate_still_prefers_a_higher_related_rate_over_a_lower_one() {
        // Once the running best is already related to the source, a *later, higher* related rate
        // must still be able to replace it -- only an unrelated rate may never displace a related
        // best. A 192 kHz source relates to 48 kHz (4:1) and 96 kHz (2:1) alike; the closer, higher
        // one should win.
        let mut caps = ClientCapabilities::reference_native();
        caps.audio_sink.pcm_sample_rates = vec![44_100, 48_000, 96_000];
        assert_eq!(preferred_rate(&caps, 192_000), 96_000);

        // The same shape with the sink's real hd_avr rate list and a 384 kHz source: 48/96/192 kHz
        // are all related (384 is a multiple of each), and the ladder must climb all the way to the
        // highest, not stop at the first one it meets.
        caps.audio_sink = lumen_caps::AudioSinkCaps::hd_avr("AVR");
        assert_eq!(preferred_rate(&caps, 384_000), 192_000);
    }

    #[test]
    fn preferred_rate_picks_the_smallest_sufficient_rate_when_every_candidate_exceeds_the_source() {
        // A 22,050 Hz source with no sink rate at or below it at all -- 44,100 Hz (2x) and
        // 88,200 Hz (4x) are both related, but 88,200 Hz is list-first. The smaller, still-related
        // rate is the better choice: no candidate here loses anything (all exceed the source), so
        // the one closest to it -- the simplest resample -- should win, not whichever sorts first.
        let mut caps = ClientCapabilities::reference_native();
        caps.audio_sink.pcm_sample_rates = vec![88_200, 44_100];
        assert_eq!(preferred_rate(&caps, 22_050), 44_100);
    }

    #[test]
    fn preferred_rate_prefers_a_rate_at_or_under_the_source_over_any_forced_above_it() {
        // A tier split, not a single closest-wins rule: 48,000 Hz is numerically closer to the
        // 44,100 Hz source than 32,000 Hz is, but 48,000 Hz is forced above the source while
        // 32,000 Hz sits at or under it -- and a rate that need not exceed the source always wins.
        let mut caps = ClientCapabilities::reference_native();
        caps.audio_sink.pcm_sample_rates = vec![48_000, 32_000];
        assert_eq!(preferred_rate(&caps, 44_100), 32_000);
    }

    #[test]
    fn a_burn_in_forced_transcode_still_respects_the_sources_own_bitrate() {
        // The HDR10 source from `hdr_source` plus `reference_native` direct-plays the video outright
        // (see `no_rolloff_is_graded_when_the_display_already_handles_the_hdr_format`, a few tests
        // up) -- the one way left to force a video transcode here is a subtitle the client can
        // neither render nor fetch out of band, pushing the burn-in path through `VideoPath::Copy`'s
        // own branch.
        let mut source = hdr_source(1_000);
        source.bitrate_bps = Some(5_000_000);
        source.subtitles.push(SubtitleStream {
            index: 0,
            codec: SubtitleCodec::Pgs,
            language: Language::new("eng"),
            title: None,
            flags: StreamFlags::enabled(),
            external: false,
        });
        let selection = Selection { video: Some(0), audio: None, subtitle: Some(0) };
        let caps = ClientCapabilities {
            subtitles: SubtitleCaps { renderable: vec![], accepts_out_of_band: false },
            ..ClientCapabilities::reference_native()
        };

        let outcome = plan(&source, selection, &caps);
        assert_eq!(outcome.subtitle, SubtitleDelivery::BurnedIn);
        match outcome.video {
            VideoPath::Transcode(spec) => assert_eq!(
                spec.max_bitrate_bps,
                Some(5_000_000),
                "a burn-in re-encode must never be allowed to exceed the source's own bitrate"
            ),
            other => panic!("expected a burn-in-forced transcode, got {other:?}"),
        }
    }
}
