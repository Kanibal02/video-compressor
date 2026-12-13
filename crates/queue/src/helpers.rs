//! Pure helpers the settings UI needs: encoder choice and trim input parsing.

use vidcomp_core::{Codec, ENCODERS, EncoderSpec, Trim, encoder_by_name, parse_time};

/// The best encoder for `codec` (Python `_pick_codec`): GPU before CPU in table order
/// (NVENC > QSV > AMF > CPU), but staying with the family of `current` when that family has
/// an encoder for the codec. `available` is the detected list, or `None` before detection
/// finished (then every known encoder counts). `None` if nothing can produce `codec`.
pub fn preferred_encoder(
    codec: Codec,
    current: &str,
    available: Option<&[&'static EncoderSpec]>,
) -> Option<&'static EncoderSpec> {
    let usable = |e: &EncoderSpec| available.is_none_or(|a| a.iter().any(|x| x.name == e.name));
    let current = encoder_by_name(current);
    let mut cands = ENCODERS.iter().filter(|e| e.codec == codec && usable(e));
    let first = cands.clone().next()?;
    let same_family = current.and_then(|cur| cands.find(|e| e.family == cur.family));
    Some(same_family.unwrap_or(first))
}

/// The encoder to switch to when `configured` isn't usable on this PC (Python
/// `_on_encoders_ready`): the first detected one. `None` when `configured` is available or
/// nothing was detected at all (then leave the setting alone).
pub fn fallback_encoder(
    configured: &str,
    available: &[&'static EncoderSpec],
) -> Option<&'static EncoderSpec> {
    if available.iter().any(|e| e.name == configured) {
        return None;
    }
    available.first().copied()
}

/// Reads the trim dialog's two text fields (formats `75`, `1:15`, `0:01:15.5`; empty means
/// "not set") for a clip of `duration` seconds, like the Python `TrimDialog`. A start of 0
/// and an end within 10 ms of the clip's end are stored as "not set". The error is the
/// message to show the user.
pub fn trim_from_text(start: &str, end: &str, duration: f64) -> Result<Trim, String> {
    let s = parse_time(start).map_err(|e| e.to_string())?;
    let e = parse_time(end).map_err(|e| e.to_string())?;
    if let Some(sv) = s
        && sv >= e.unwrap_or(duration)
    {
        return Err("Start must be before end.".into());
    }
    Ok(Trim::new(
        s.filter(|v| *v != 0.0),
        e.filter(|v| *v < duration - 0.01),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vidcomp_core::Family;

    fn names(list: &[&str]) -> Vec<&'static EncoderSpec> {
        list.iter().filter_map(|n| encoder_by_name(n)).collect()
    }

    #[test]
    fn codec_pick_prefers_gpu_and_current_family() {
        let nv_cpu = names(&[
            "h264_nvenc",
            "hevc_nvenc",
            "av1_nvenc",
            "libx264",
            "libx265",
            "libsvtav1",
        ]);
        let pick = |codec, cur: &str, avail: Option<&[&'static EncoderSpec]>| {
            preferred_encoder(codec, cur, avail).map(|e| e.name)
        };
        assert_eq!(
            pick(Codec::Av1, "hevc_nvenc", Some(&nv_cpu)),
            Some("av1_nvenc")
        );
        assert_eq!(pick(Codec::H264, "libx265", Some(&nv_cpu)), Some("libx264"));
        assert_eq!(
            pick(Codec::Hevc, "unknown", Some(&nv_cpu)),
            Some("hevc_nvenc")
        );
        // Before detection every encoder counts; QSV user stays on QSV.
        assert_eq!(pick(Codec::Av1, "h264_qsv", None), Some("av1_qsv"));
        // Family without that codec available -> best other one.
        let qsv_h264_only = names(&["h264_qsv", "hevc_amf", "libx265"]);
        assert_eq!(
            pick(Codec::Hevc, "h264_qsv", Some(&qsv_h264_only)),
            Some("hevc_amf")
        );
        assert_eq!(pick(Codec::Av1, "h264_qsv", Some(&qsv_h264_only)), None);
        assert_eq!(
            preferred_encoder(Codec::Hevc, "libx264", Some(&nv_cpu)).map(|e| e.family),
            Some(Family::Cpu)
        );
    }

    #[test]
    fn fallback_only_when_unavailable() {
        let cpu = names(&["libx264", "libx265"]);
        assert_eq!(
            fallback_encoder("hevc_nvenc", &cpu).map(|e| e.name),
            Some("libx264")
        );
        assert_eq!(fallback_encoder("libx265", &cpu), None);
        assert_eq!(fallback_encoder("hevc_nvenc", &[]), None);
    }

    #[test]
    fn trim_text() {
        assert_eq!(trim_from_text("", "", 60.0), Ok(Trim::NONE));
        assert_eq!(trim_from_text("0", "1:00", 60.0), Ok(Trim::NONE));
        assert_eq!(
            trim_from_text("5", "1:10.5", 100.0),
            Ok(Trim::new(Some(5.0), Some(70.5)))
        );
        assert_eq!(
            trim_from_text("30", "20", 60.0),
            Err("Start must be before end.".to_string())
        );
        assert_eq!(
            trim_from_text("60", "", 60.0),
            Err("Start must be before end.".to_string())
        );
        assert!(trim_from_text("abc", "", 60.0).is_err());
    }
}
