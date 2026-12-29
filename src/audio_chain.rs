//! Maps Lavalink filters onto an ffmpeg `-af` filter graph.
//!
//! Volume is applied by Songbird, not here. Karaoke and distortion are not
//! implemented, so they are not listed as supported and are ignored.
//! The mappings below are approximations of Lavaplayer's DSP, not bit-exact.

use crate::protocol::Filters;

/// Filters this node applies. Reported in `/v4/info`.
pub const SUPPORTED: &[&str] = &[
    "volume",
    "equalizer",
    "timescale",
    "tremolo",
    "vibrato",
    "rotation",
    "channelMix",
    "lowPass",
];

/// Centre frequencies of the 15 Lavalink equalizer bands.
const BAND_FREQUENCIES: [f64; 15] = [
    25.0, 40.0, 63.0, 100.0, 160.0, 250.0, 400.0, 630.0, 1000.0, 1600.0, 2500.0, 4000.0, 6300.0,
    10000.0, 16000.0,
];

const EPSILON: f64 = 1e-6;

/// Returns the ffmpeg filter chain for these filters, or `None` if no
/// audio filtering is needed.
pub fn build(filters: &Filters, enabled: impl Fn(&str) -> bool) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();

    if enabled("equalizer") {
        if let Some(bands) = &filters.equalizer {
            for band in bands {
                let frequency = usize::try_from(band.band)
                    .ok()
                    .and_then(|index| BAND_FREQUENCIES.get(index).copied());
                if let (Some(frequency), true) = (frequency, band.gain.abs() > 0.0) {
                    // Gain is a linear multiplier offset from unity, converted to dB.
                    let db = 20.0 * f64::from((1.0 + band.gain).max(1e-4)).log10();
                    parts.push(format!(
                        "equalizer=f={frequency:.1}:width_type=o:width=1:g={db:.3}"
                    ));
                }
            }
        }
    }

    if enabled("timescale") {
        if let Some(ts) = &filters.timescale {
            let changed = (ts.speed - 1.0).abs() > EPSILON
                || (ts.pitch - 1.0).abs() > EPSILON
                || (ts.rate - 1.0).abs() > EPSILON;
            if changed {
                // Pitch shifts by resampling. Tempo then compensates for the
                // pitch change, and speed and rate scale the tempo.
                parts.push(format!("asetrate={:.3}", 48_000.0 * ts.pitch));
                parts.push("aresample=48000".to_string());
                parts.extend(tempo_chain(ts.speed * ts.rate / ts.pitch));
            }
        }
    }

    if enabled("tremolo") {
        if let Some(t) = &filters.tremolo {
            parts.push(format!(
                "tremolo=f={:.3}:d={:.4}",
                t.frequency.clamp(0.1, 20.0),
                t.depth.clamp(0.0001, 1.0)
            ));
        }
    }

    if enabled("vibrato") {
        if let Some(v) = &filters.vibrato {
            parts.push(format!(
                "vibrato=f={:.3}:d={:.4}",
                v.frequency.clamp(0.1, 14.0),
                v.depth.clamp(0.0001, 1.0)
            ));
        }
    }

    if enabled("channelMix") {
        if let Some(mix) = &filters.channel_mix {
            let identity = (mix.left_to_left - 1.0).abs() < 1e-6
                && mix.left_to_right.abs() < 1e-6
                && mix.right_to_left.abs() < 1e-6
                && (mix.right_to_right - 1.0).abs() < 1e-6;
            if !identity {
                parts.push(format!(
                    "pan=stereo|c0={:.4}*c0+{:.4}*c1|c1={:.4}*c0+{:.4}*c1",
                    mix.left_to_left, mix.right_to_left, mix.left_to_right, mix.right_to_right
                ));
            }
        }
    }

    if enabled("lowPass") {
        if let Some(lp) = &filters.low_pass {
            if lp.smoothing > 1.0 {
                let cutoff = (20_000.0 / f64::from(lp.smoothing)).clamp(20.0, 20_000.0);
                parts.push(format!("lowpass=f={cutoff:.1}"));
            }
        }
    }

    if enabled("rotation") {
        if let Some(r) = &filters.rotation {
            if r.rotation_hz.abs() > EPSILON {
                // Two out-of-phase amplitude LFOs approximate audio panning.
                let hz = r.rotation_hz.abs().clamp(0.01, 100.0);
                parts.push(format!(
                    "apulsator=mode=sine:hz={hz:.4}:offset_l=0:offset_r=0.5"
                ));
            }
        }
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join(","))
    }
}

/// `atempo` only accepts values in a limited range per instance, so chain them.
fn tempo_chain(mut tempo: f64) -> Vec<String> {
    let mut out = Vec::new();
    while tempo > 2.0 {
        out.push("atempo=2.0".to_string());
        tempo /= 2.0;
    }
    while tempo < 0.5 {
        out.push("atempo=0.5".to_string());
        tempo *= 2.0;
    }
    if (tempo - 1.0).abs() > EPSILON {
        out.push(format!("atempo={tempo:.6}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{
        Band, ChannelMix, Distortion, Karaoke, LowPass, Rotation, Tremolo, Timescale, Vibrato,
    };
    use crate::test_support::tone_wav;
    use std::process::{Command, Stdio};

    fn run_chain(chain: &str) -> bool {
        Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-i"])
            .arg(tone_wav())
            .args(["-af", chain, "-f", "null", "-"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map(|o| {
                if !o.status.success() {
                    eprintln!("ffmpeg rejected chain {chain}: {}", String::from_utf8_lossy(&o.stderr));
                }
                o.status.success()
            })
            .unwrap_or(false)
    }

    #[test]
    fn every_supported_filter_produces_a_chain_ffmpeg_accepts() {
        let filters = Filters {
            volume: Some(1.5),
            equalizer: Some(vec![Band { band: 0, gain: 0.5 }, Band { band: 14, gain: -0.2 }]),
            karaoke: Some(Karaoke::default()),
            timescale: Some(Timescale { speed: 1.25, pitch: 1.1, rate: 0.9 }),
            tremolo: Some(Tremolo { frequency: 4.0, depth: 0.8 }),
            vibrato: Some(Vibrato { frequency: 6.0, depth: 0.4 }),
            rotation: Some(Rotation { rotation_hz: 0.2 }),
            distortion: Some(Distortion::default()),
            channel_mix: Some(ChannelMix { left_to_left: 0.5, left_to_right: 0.5, right_to_left: 0.5, right_to_right: 0.5 }),
            low_pass: Some(LowPass { smoothing: 20.0 }),
            ..Filters::default()
        };
        let chain = build(&filters, |_| true).expect("filters should produce a chain");
        assert!(run_chain(&chain), "chain rejected: {chain}");
    }

    #[test]
    fn extreme_timescale_is_split_into_valid_tempo_steps() {
        let filters = Filters {
            timescale: Some(Timescale { speed: 4.0, pitch: 0.5, rate: 1.0 }),
            ..Filters::default()
        };
        let chain = build(&filters, |_| true).expect("chain");
        assert!(run_chain(&chain), "chain rejected: {chain}");
    }

    #[test]
    fn disabled_filters_are_left_out() {
        let filters = Filters {
            tremolo: Some(Tremolo::default()),
            ..Filters::default()
        };
        assert_eq!(build(&filters, |name| name != "tremolo"), None);
    }

    #[test]
    fn no_filters_means_no_chain() {
        assert_eq!(build(&Filters::default(), |_| true), None);
    }
}
