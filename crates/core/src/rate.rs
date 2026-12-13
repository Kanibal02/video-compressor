//! Size aiming: turning a size target into the video bitrate asked of the encoder, and
//! correcting it after an overshoot.
//!
//! The plan's `video_kbps` is the nominal rate shown to the user (golden-tested against the
//! Python engine, which assumed a flat 2 kbps of container overhead). The rate actually
//! requested is derived here from a byte model of the output file, measured on real
//! encodes:
//!
//! * audio: the nominal bitrate (AAC lands at 0.97-0.99 of it, so this errs low on video);
//! * container: mp4 (with `+faststart`) adds 4500 B + 17 B per video frame + 10 B per audio
//!   packet (measured 40-160 KB per file, worst model error 0.16% of the file size); mkv adds
//!   about 1 KB + 7 B per packet (measured 5-77 KB), modelled as 2000 B + 8 B per packet;
//! * NVENC start-up: with `-maxrate` equal to `-b:v` the encoder can still spend the initial
//!   VBV buffer on top of `rate x duration`. Measured worst cases were about half the
//!   buffer (8 s clips: +4.9% / +6.3% with a 1 s buffer, +1.6% / +2.9% with 0.5 s), so half
//!   of it is kept free. On a 100 s file that is 0.5% of the budget. Under 10 s the buffer
//!   shrinks with the clip (see [`VERY_SHORT_CLIP_SECS`]).

use crate::encoders::{Codec, EncoderSpec, Family};
use crate::plan::Plan;
use crate::pyfmt::{py_max, py_min};
use crate::settings::{AudioCodec, AudioMode, Container, Settings};

/// Clips shorter than this get half the NVENC VBV buffer. The start-up overshoot is about
/// a fixed number of seconds' worth of bits, so its share grows as clips get shorter: a
/// 1 s buffer needs a 0.5 s reserve (3.3% of a 15 s clip, more than the safety margin),
/// half a buffer 0.25 s. Half a buffer measured as accurate or tighter on 40 s clips too
/// (HEVC turbo 0.987-1.008x vs 0.987-1.017x) with the same VMAF at equal size; 1 s stays
/// the default for longer files, where most of the validation was done.
pub(crate) const SHORT_CLIP_SECS: f64 = 30.0;

/// Clips shorter than this get a VBV buffer of [`VERY_SHORT_VBV_SHARE`] of their length
/// instead of a fixed half second, with [`VERY_SHORT_STARTUP_SHARE`] of it kept free.
///
/// How much of the buffer the encoder spends at the start depends on the content: measured
/// on 3-9 s cuts with HEVC Turbo (p1), anything from none of a 0.5 s buffer to 0.46 s of it.
/// On a 3 s clip that is a spread of 15% of the file: results ran from 91.0% to 99.4% of the
/// target, and 2 of 18 clips went over and had to be encoded twice. A buffer that is a fixed
/// share of the clip bounds the spread by that share. Measured with this rule on the same
/// 18 cuts: 94.3-98.6% of the target, none encoded twice, VMAF +0.25 on average (-0.6 to
/// +1.6; the first 30 frames +0.4). On 36 cuts of 3 and 6 s each (Turbo and normal), H.264
/// landed at 94.3-98.4% with it and AV1 at 79.1-98.7% (its B-frames, not the buffer: twice
/// the buffer left its low Turbo cases within 1.5 points), none over. HEVC without Turbo
/// keeps half a second instead (see [`keeps_half_second`]).
pub(crate) const VERY_SHORT_CLIP_SECS: f64 = 10.0;
/// VBV buffer of a very short clip, as a share of its length (0.5 s at 10 s, where the
/// fixed half second takes over).
const VERY_SHORT_VBV_SHARE: f64 = 0.05;
/// No buffer below this, however short the clip: the encoder needs room for a key frame.
const MIN_VBV_SECS: f64 = 0.1;
/// Share of a very short clip's buffer kept free: more than [`STARTUP_SHARE`], because the
/// most that was spent (0.92 of the buffer) minus the reserve must stay inside the safety
/// margin, which is all a clip this short has.
const VERY_SHORT_STARTUP_SHARE: f64 = 0.6;

/// Never request less than this on a first attempt (the planner's own floor).
const MIN_FIRST_KBPS: f64 = 60.0;
/// Never request less than this on a retry (as in Python).
const MIN_RETRY_KBPS: f64 = 30.0;
/// The request may exceed the plan's nominal rate by at most this factor (reachable only
/// through a calibration below 1.0, which only non-NVENC keys can learn).
const MAX_ABOVE_PLAN: f64 = 1.12;
/// Share of the VBV buffer kept free for the encoder's start-up overshoot.
const STARTUP_SHARE: f64 = 0.5;
/// Extra room on a retry, since a re-encode at a lower rate doesn't land exactly at the
/// same ratio. Applied once, on top of the safety margin already in the budget.
const RETRY_FACTOR: f64 = 0.99;

/// Seconds of the requested rate that NVENC gets as VBV buffer (`-bufsize`): 1 s, 0.5 s
/// for clips under 30 s, and 5% of the length (at least 0.1 s) for clips under 10 s, except
/// hevc_nvenc outside Turbo, which keeps 0.5 s there down to 1 s (see [`keeps_half_second`]).
/// `None` for other encoders, whose arguments were left as they were. `turbo`: Turbo is on.
pub(crate) fn nvenc_vbv_secs(enc: &EncoderSpec, duration: f64, turbo: bool) -> Option<f64> {
    (enc.family == Family::Nvenc).then(|| {
        if duration >= SHORT_CLIP_SECS {
            1.0
        } else if duration >= VERY_SHORT_CLIP_SECS || keeps_half_second(enc, duration, turbo) {
            0.5
        } else {
            very_short_vbv_secs(duration)
        }
    })
}

/// The proportional buffer of a clip under [`VERY_SHORT_CLIP_SECS`].
fn very_short_vbv_secs(duration: f64) -> f64 {
    py_max(VERY_SHORT_VBV_SHARE * duration, MIN_VBV_SECS)
}

/// hevc_nvenc outside Turbo keeps the 0.5 s buffer on clips under [`VERY_SHORT_CLIP_SECS`]
/// and from [`HALF_SECOND_MIN_SECS`] up (its start-up reserve stays that of the proportional
/// buffer, 3% of the clip).
///
/// Its presets above p1 use B-frames, and with a buffer of only 0.15-0.3 s (a few frames on
/// a 3-6 s clip) the encoder spent far less than asked: 79.9-97.8% of the target on 18 cuts
/// of 3 and 6 s (2-10 MB, 1440p and 2160p sources). With 0.5 s the same cuts landed at
/// 92.9-99.4%, none over, and each within 0.2 points of before or higher. The most it spent
/// of that buffer at the start was 0.14 s on a 3 s clip and 0.22 s on a 6 s clip, which the
/// reserve plus the safety margin cover (0.15 s and 0.30 s). VMAF on four of the cuts:
/// +0.45, -0.01, +3.64 and 0.00. Turbo (p1, no B-frames) spent up to 0.46 s of a 0.5 s
/// buffer, which is why it keeps the proportional one, and so do h264_nvenc (94.3-98.4%
/// with it) and av1_nvenc (whose low cases a bigger buffer did not lift).
///
/// Under 3 s neither buffer hits the target in one encode. On 50 cuts of 0.5-2.5 s (2 and
/// 8 Mbps targets, two 2160p sources) the first encode with 0.5 s came out at 89.5-139.8% of
/// the target, 27 over (encoded again, ending at 87.4-104.3%), and with the proportional
/// buffer at 76.3-97.9%, none over but 25 under 90%; 0.2 s and 0.3 s buffers and larger
/// reserves were no better. Low rates spend much of a 0.5 s buffer at the start (up to
/// 0.34 s) and high rates starve with a small one. Half a second is kept down to 1 s, where
/// the corrected encodes ended at 89.4-99.9% on 40 cuts, none over; below it two of ten
/// 0.5 s cuts still ended over the target after three encodes (100.7% and 104.3%), so those
/// get the proportional buffer: one encode, never over, but 77.9-95.4% (8 of 10 under 90%).
fn keeps_half_second(enc: &EncoderSpec, duration: f64, turbo: bool) -> bool {
    enc.codec == Codec::Hevc && !turbo && duration >= HALF_SECOND_MIN_SECS
}

/// Shortest clip for which [`keeps_half_second`] applies.
const HALF_SECOND_MIN_SECS: f64 = 1.0;

/// Seconds of the requested rate kept free for the encoder's start-up overshoot: half the
/// buffer, and under [`VERY_SHORT_CLIP_SECS`] [`VERY_SHORT_STARTUP_SHARE`] of the
/// proportional buffer (3% of the clip) whatever buffer the encoder gets.
fn startup_secs(enc: &EncoderSpec, duration: f64, turbo: bool) -> f64 {
    match nvenc_vbv_secs(enc, duration, turbo) {
        None => 0.0,
        Some(_) if duration < VERY_SHORT_CLIP_SECS => {
            very_short_vbv_secs(duration) * VERY_SHORT_STARTUP_SHARE
        }
        Some(vbv) => vbv * STARTUP_SHARE,
    }
}

/// Bytes of an mp4/mkv file that are neither video nor audio packets.
fn container_overhead(container: Container, video_frames: f64, audio_packets: f64) -> f64 {
    match container {
        Container::Mp4 => 4500.0 + 17.0 * video_frames + 10.0 * audio_packets,
        Container::Mkv => 2000.0 + 8.0 * (video_frames + audio_packets),
    }
}

/// Audio packets per second per stream: AAC frames are 1024 samples (46.875/s at 48 kHz),
/// Opus 20 ms. Stream-copied audio is unknown; 50/s is above every common codec.
fn audio_packet_rate(s: &Settings) -> f64 {
    match s.audio_codec {
        AudioCodec::Aac => 46.875,
        AudioCodec::Copy if s.audio_mode == AudioMode::Mix => 46.875, // mixing re-encodes to AAC
        AudioCodec::Opus | AudioCodec::Copy => 50.0,
    }
}

/// What a file of the plan's duration is expected to hold besides video.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SizeModel {
    duration: f64,
    audio_bytes: f64,
    overhead: f64,
    /// Seconds of the requested rate the encoder may add at the start (see module docs).
    startup_secs: f64,
}

impl SizeModel {
    /// The model for `plan` encoded with `s` (turbo already applied) and encoder `enc`.
    pub(crate) fn new(plan: &Plan, s: &Settings, enc: &EncoderSpec) -> Self {
        let duration = plan.duration;
        let streams = f64::from(plan.audio_streams);
        let audio_bytes = plan.audio_kbps as f64 * streams * 125.0 * duration;
        let frames = py_max(0.0, plan.fps) * duration;
        let packets = audio_packet_rate(s) * streams * duration;
        let startup = startup_secs(enc, duration, s.turbo);
        Self {
            duration,
            audio_bytes,
            overhead: container_overhead(s.container, frames, packets),
            startup_secs: startup,
        }
    }

    /// Video bytes that leave the file at `target x (1 - margin%)`.
    fn video_budget(&self, target: i64, margin_pct: f64) -> f64 {
        target as f64 * (1.0 - margin_pct / 100.0) - self.audio_bytes - self.overhead
    }

    /// Video bytes the model expects for a request of `kbps` (before calibration).
    pub(crate) fn expected_video(&self, kbps: f64) -> f64 {
        kbps * 125.0 * (self.duration + self.startup_secs)
    }

    /// Video bytes in a finished file of `size` bytes, by the model.
    pub(crate) fn measured_video(&self, size: u64) -> f64 {
        py_max(1.0, size as f64 - self.audio_bytes - self.overhead)
    }
}

/// The first attempt's video kbps: the budget left by the size model, divided by the
/// encoder's learned over/undershoot `calibration`. Never more than the plan's nominal rate
/// before calibration (the plan may have capped it at the source's bitrate), never more
/// than [`MAX_ABOVE_PLAN`] x nominal after it, and never below the planner's 60 kbps floor.
pub(crate) fn first_request(
    model: &SizeModel,
    target: i64,
    margin_pct: f64,
    planned_kbps: f64,
    calibration: f64,
) -> f64 {
    let per_kbps = model.expected_video(1.0);
    let aimed = if per_kbps > 0.0 {
        model.video_budget(target, margin_pct) / per_kbps
    } else {
        planned_kbps
    };
    let cal = if calibration.is_finite() && calibration > 0.0 {
        calibration
    } else {
        1.0
    };
    let v = py_min(aimed, planned_kbps) / cal;
    let floor = py_min(MIN_FIRST_KBPS, planned_kbps);
    py_max(floor, py_min(v, planned_kbps * MAX_ABOVE_PLAN))
}

/// The next attempt's kbps after a file of `size` bytes overshot `target`: the previous
/// request scaled by how far the video was off, once, with a little extra room. Never
/// higher than the previous request.
pub(crate) fn retry_request(
    model: &SizeModel,
    previous_kbps: f64,
    target: i64,
    margin_pct: f64,
    size: u64,
) -> f64 {
    let want = model.video_budget(target, margin_pct);
    let got = model.measured_video(size);
    let v = py_max(MIN_RETRY_KBPS, previous_kbps * (want / got) * RETRY_FACTOR);
    py_min(v, previous_kbps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoders::encoder_or_default;

    fn plan(duration: f64, fps: f64, audio_kbps: i64, streams: u32) -> Plan {
        Plan {
            duration,
            fps,
            audio_kbps,
            audio_streams: streams,
            ..Default::default()
        }
    }

    #[test]
    fn mp4_and_mkv_overhead() {
        let s = Settings::default();
        let enc = encoder_or_default("libx264");
        let m = SizeModel::new(&plan(100.0, 60.0, 128, 1), &s, enc);
        // 4500 + 17 * 6000 frames + 10 * 4687.5 packets
        assert!((m.overhead - 153_375.0).abs() < 1e-6, "{}", m.overhead);
        assert_eq!(m.audio_bytes, 1_600_000.0);
        assert_eq!(m.startup_secs, 0.0);
        let mkv = Settings {
            container: Container::Mkv,
            audio_codec: AudioCodec::Opus,
            ..Default::default()
        };
        let m = SizeModel::new(&plan(100.0, 30.0, 96, 1), &mkv, enc);
        // 2000 + 8 * (3000 frames + 5000 packets); measured 57,640 for this shape
        assert_eq!(m.overhead, 66_000.0);
        let silent = SizeModel::new(&plan(25.0, 24.0, 128, 0), &mkv, enc);
        assert_eq!((silent.audio_bytes, silent.overhead), (0.0, 6_800.0));
    }

    #[test]
    fn nvenc_buffer_depends_on_length() {
        let hevc = encoder_or_default("hevc_nvenc");
        for turbo in [false, true] {
            assert_eq!(nvenc_vbv_secs(hevc, 29.9, turbo), Some(0.5));
            assert_eq!(nvenc_vbv_secs(hevc, 30.0, turbo), Some(1.0));
            assert_eq!(
                nvenc_vbv_secs(encoder_or_default("hevc_qsv"), 5.0, turbo),
                None
            );
        }
        let m = SizeModel::new(&plan(20.0, 60.0, 0, 0), &Settings::default(), hevc);
        assert_eq!(m.startup_secs, 0.25);
        assert_eq!(m.expected_video(1000.0), 1000.0 * 125.0 * 20.25);
        let qsv = SizeModel::new(
            &plan(5.0, 60.0, 0, 0),
            &Settings::default(),
            encoder_or_default("hevc_qsv"),
        );
        assert_eq!(qsv.startup_secs, 0.0);
    }

    /// Under 10 s the buffer is 5% of the clip (never under 0.1 s) and 60% of it is kept
    /// free, so the reserve is 3% of the clip whatever its length.
    #[test]
    fn very_short_clips_get_a_buffer_in_proportion() {
        let turbo = Settings {
            turbo: true,
            ..Default::default()
        };
        for (name, s) in [
            ("hevc_nvenc", &turbo),
            ("h264_nvenc", &Settings::default()),
            ("h264_nvenc", &turbo),
            ("av1_nvenc", &Settings::default()),
            ("av1_nvenc", &turbo),
        ] {
            let enc = encoder_or_default(name);
            assert_eq!(nvenc_vbv_secs(enc, 10.0, s.turbo), Some(0.5));
            let secs = |d: f64| nvenc_vbv_secs(enc, d, s.turbo).unwrap();
            assert!((secs(9.99) - 0.4995).abs() < 1e-12);
            assert!((secs(6.0) - 0.3).abs() < 1e-12);
            assert!((secs(3.0) - 0.15).abs() < 1e-12);
            assert_eq!((secs(1.0), secs(0.2)), (0.1, 0.1));
            for d in [3.0, 6.0, 9.0] {
                let m = SizeModel::new(&plan(d, 60.0, 0, 0), s, enc);
                assert!((m.startup_secs / d - 0.03).abs() < 1e-12, "{name} {d}");
            }
            // No jump in the request where the rules meet.
            let at = |d: f64| SizeModel::new(&plan(d, 60.0, 0, 0), s, enc);
            let step = at(10.0).startup_secs - at(9.999).startup_secs;
            assert!(step.abs() < 0.06, "{step}");
        }
    }

    /// hevc_nvenc outside Turbo keeps a 0.5 s buffer under 10 s, but the reserve is still
    /// 3% of the clip (60% of the proportional buffer), so the request doesn't drop.
    #[test]
    fn short_normal_hevc_keeps_half_a_second_with_the_short_reserve() {
        let hevc = encoder_or_default("hevc_nvenc");
        let normal = Settings::default();
        for d in [1.0, 2.0, 3.0, 6.0, 9.99] {
            assert_eq!(nvenc_vbv_secs(hevc, d, false), Some(0.5));
        }
        // Under 1 s the proportional buffer (0.1 s at least), as for the other encoders.
        assert_eq!(nvenc_vbv_secs(hevc, 0.999, false), Some(0.1));
        assert_eq!(nvenc_vbv_secs(hevc, 0.2, false), Some(0.1));
        assert!((nvenc_vbv_secs(hevc, 3.0, true).unwrap() - 0.15).abs() < 1e-12);
        for d in [3.0, 6.0, 9.0] {
            let m = SizeModel::new(&plan(d, 60.0, 0, 0), &normal, hevc);
            assert!((m.startup_secs / d - 0.03).abs() < 1e-12, "{d}");
        }
        let tiny = SizeModel::new(&plan(1.0, 60.0, 0, 0), &normal, hevc);
        assert!((tiny.startup_secs - 0.06).abs() < 1e-12);
        let at = |d: f64| SizeModel::new(&plan(d, 60.0, 0, 0), &normal, hevc);
        assert!((at(10.0).startup_secs - at(9.999).startup_secs).abs() < 0.06);
        // The request at 3 s is the same as Turbo's: only the buffer differs.
        let turbo = Settings {
            turbo: true,
            ..Default::default()
        };
        let t = SizeModel::new(&plan(3.0, 60.0, 128, 1), &turbo, hevc);
        let n = SizeModel::new(&plan(3.0, 60.0, 128, 1), &normal, hevc);
        assert_eq!(
            first_request(&t, 2_000_000, 2.0, 9_000.0, 1.0),
            first_request(&n, 2_000_000, 2.0, 9_000.0, 1.0)
        );
    }

    /// 100 MB over 100 s at 60 fps with 128k AAC in mp4, HEVC NVENC, 2.5% margin.
    #[test]
    fn first_request_uses_the_byte_model() {
        let s = Settings::default();
        let enc = encoder_or_default("hevc_nvenc");
        let m = SizeModel::new(&plan(100.0, 60.0, 128, 1), &s, enc);
        let v = first_request(&m, 100_000_000, 2.5, 9_000.0, 1.0);
        let budget = 97_500_000.0 - 1_600_000.0 - 153_375.0;
        assert!((v - budget / 125.0 / 100.5).abs() < 1e-9, "{v}");
        // The plan's nominal rate caps the request (a plan capped at the source bitrate).
        assert_eq!(first_request(&m, 100_000_000, 2.5, 5_000.0, 1.0), 5_000.0);
        // Calibration only divides; a factor under 1 is limited to MAX_ABOVE_PLAN.
        let low = first_request(&m, 100_000_000, 2.5, 5_000.0, 0.5);
        assert!((low - 5_600.0).abs() < 1e-9, "{low}");
        assert!((first_request(&m, 100_000_000, 2.5, 9_000.0, 1.1) - v / 1.1).abs() < 1e-9);
        // Garbage calibration values are ignored rather than producing NaN.
        assert_eq!(
            first_request(&m, 100_000_000, 2.5, 5_000.0, f64::NAN),
            5_000.0
        );
        // A target smaller than the audio still gets the planner's floor.
        assert_eq!(first_request(&m, 1_000, 2.5, 60.0, 1.0), 60.0);
        assert_eq!(first_request(&m, 1_000, 2.5, 40.0, 1.0), 40.0);
    }

    #[test]
    fn retry_is_one_correction_and_never_upward() {
        let s = Settings::default();
        let enc = encoder_or_default("hevc_nvenc");
        let m = SizeModel::new(&plan(100.0, 60.0, 128, 1), &s, enc);
        let target = 100_000_000;
        let budget = m.video_budget(target, 2.5);
        // Video came out 10% over the budget: the next request is 1/1.1 of the last, x0.99.
        let size = (budget * 1.1 + m.audio_bytes + m.overhead) as u64;
        let v = retry_request(&m, 8_000.0, target, 2.5, size);
        assert!((v - 8_000.0 / 1.1 * 0.99).abs() < 0.01, "{v}");
        // A file that is over the target but whose video is under the budget (margin
        // set negative) must not raise the request.
        let v = retry_request(&m, 8_000.0, target, -5.0, target as u64 + 1);
        assert_eq!(v, 8_000.0);
        assert_eq!(
            retry_request(&m, 100.0, target, 2.5, 10 * target as u64),
            30.0
        );
    }
}
