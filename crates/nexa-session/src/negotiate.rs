//! Codec negotiation (§3.5): the host takes `encode ∩ decode` and scores by mode.

use nexa_wire::control::{Caps, Chroma, Codec, CodecCap, Mode};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chosen {
    pub codec: Codec,
    pub chroma: Chroma,
    pub max_w: u32,
    pub max_h: u32,
}

/// §3.5's order for a mode, best first. Game mode prefers encoders with reference
/// frame invalidation; every entry here is the §3.5 order among codecs that have it.
fn ranking(mode: Mode) -> &'static [(Codec, Chroma)] {
    use Chroma::{Yuv420, Yuv444};
    use Codec::{Av1, H264, Hevc};
    match mode {
        Mode::Office => &[
            (Hevc, Yuv444),
            (Av1, Yuv444),
            (Av1, Yuv420),
            (Hevc, Yuv420),
            (H264, Yuv420),
        ],
        Mode::Balanced => &[(Av1, Yuv420), (Hevc, Yuv420), (H264, Yuv420)],
        Mode::Game => &[(Hevc, Yuv420), (Av1, Yuv420), (H264, Yuv420)],
    }
}

fn find(list: &[CodecCap], codec: Codec, chroma: Chroma) -> Option<&CodecCap> {
    list.iter().find(|c| {
        c.codec == codec as i32 && c.chroma == chroma as i32 && c.max_w > 0 && c.max_h > 0
    })
}

/// The best format for `mode`, or `None` if the two ends share nothing.
pub fn choose(host: &Caps, viewer: &Caps, mode: Mode) -> Option<Chosen> {
    ranking(mode).iter().find_map(|&(codec, chroma)| {
        let e = find(&host.encode, codec, chroma)?;
        let d = find(&viewer.decode, codec, chroma)?;
        Some(Chosen {
            codec,
            chroma,
            max_w: e.max_w.min(d.max_w),
            max_h: e.max_h.min(d.max_h),
        })
    })
}

/// Whether any mode could stream, so a doomed session is refused before anyone is asked.
pub fn any_common(host: &Caps, viewer: &Caps) -> bool {
    [Mode::Office, Mode::Balanced, Mode::Game]
        .into_iter()
        .any(|m| choose(host, viewer, m).is_some())
}

/// Largest even size with the display's aspect ratio that fits the codec limits.
pub fn fit_size(native_w: u32, native_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let (nw, nh) = (native_w.max(2) as f64, native_h.max(2) as f64);
    let scale = (f64::from(max_w) / nw).min(f64::from(max_h) / nh).min(1.0);
    let even = |v: f64| ((v.floor() as u32) & !1).max(2);
    (even(nw * scale), even(nh * scale))
}

/// Largest even size preserving the display's aspect ratio that fits within:
/// - pixel-area cap `max_pixels` (`0` means no pixel-area cap),
/// - single-edge cap `max_edge` (`0` means no edge cap), and
/// - explicit viewer/decoder bounds `(bound_w, bound_h)`.
///
/// Unlike a 16:9 `max_w x max_h` bounding box, this never penalizes portrait (`1440x2560`)
/// or ultrawide (`5120x1440`) monitors.
pub fn fit_area(
    native_w: u32,
    native_h: u32,
    max_pixels: u32,
    max_edge: u32,
    bound_w: u32,
    bound_h: u32,
) -> (u32, u32) {
    let (nw, nh) = (native_w.max(2) as f64, native_h.max(2) as f64);
    let cap_w = if max_edge > 0 {
        bound_w.min(max_edge)
    } else {
        bound_w
    };
    let cap_h = if max_edge > 0 {
        bound_h.min(max_edge)
    } else {
        bound_h
    };
    let mut scale = (f64::from(cap_w) / nw)
        .min(f64::from(cap_h) / nh)
        .min(1.0);
    if max_pixels > 0 {
        let area = nw * nh;
        if area > f64::from(max_pixels) {
            scale = scale.min((f64::from(max_pixels) / area).sqrt());
        }
    }
    let even = |v: f64| ((v.floor() as u32) & !1).max(2);
    let mut w = even(nw * scale).min(cap_w.max(2) & !1).max(2);
    let mut h = even(nh * scale).min(cap_h.max(2) & !1).max(2);
    // Guarantee `w * h <= max_pixels` after even-rounding when `max_pixels` is set.
    if max_pixels > 0 && u64::from(w) * u64::from(h) > u64::from(max_pixels) {
        if w >= h && w > 2 {
            w -= 2;
        } else if h > 2 {
            h -= 2;
        }
    }
    (w, h)
}

/// Pixel-area ladder used by `EncodeBudget` Stage 2 resolution step-down.
const DEGRADE_LADDER_PIXELS: [u32; 3] = [
    2560 * 1440, // 1440p
    1920 * 1080, // 1080p
    1280 * 720,  // 720p
];

/// Returns the effective `max_pixels` for a given `degrade_rung` (`0` = `base_max_pixels`).
/// Each positive rung steps down to the next strictly smaller tier in [`DEGRADE_LADDER_PIXELS`].
pub fn degrade_rung_pixels(base_max_pixels: u32, rung: u8) -> u32 {
    if rung == 0 || base_max_pixels == 0 {
        return base_max_pixels;
    }
    let mut cur = base_max_pixels;
    for _ in 0..rung {
        match DEGRADE_LADDER_PIXELS.iter().copied().find(|&p| p < cur) {
            Some(next) => cur = next,
            None => break,
        }
    }
    cur
}

/// `requested` of 0 means the mode's default; every limit that is 0 is ignored.
pub fn choose_fps(requested: u32, mode: Mode, host_max: u32, viewer_max: u32, refresh: u32) -> u32 {
    let default = if mode == Mode::Game { 120 } else { 60 };
    [host_max, viewer_max, refresh]
        .into_iter()
        .filter(|&v| v > 0)
        .fold(if requested == 0 { default } else { requested }, u32::min)
        .clamp(1, 240)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap(codec: Codec, chroma: Chroma, w: u32, h: u32) -> CodecCap {
        CodecCap {
            codec: codec as i32,
            chroma: chroma as i32,
            max_w: w,
            max_h: h,
        }
    }

    fn caps(encode: Vec<CodecCap>, decode: Vec<CodecCap>) -> Caps {
        Caps {
            encode,
            decode,
            rfi: false,
            ltr: true,
            max_fps: 120,
            max_streams: 0,
        }
    }

    #[test]
    fn intersection_of_encode_and_decode() {
        let host = caps(
            vec![
                cap(Codec::Hevc, Chroma::Yuv420, 3840, 2160),
                cap(Codec::H264, Chroma::Yuv420, 3840, 2160),
            ],
            vec![],
        );
        let viewer = caps(vec![], vec![cap(Codec::H264, Chroma::Yuv420, 1920, 1080)]);
        assert_eq!(
            choose(&host, &viewer, Mode::Game),
            Some(Chosen {
                codec: Codec::H264,
                chroma: Chroma::Yuv420,
                max_w: 1920,
                max_h: 1080,
            })
        );
    }

    #[test]
    fn nothing_in_common() {
        let host = caps(vec![cap(Codec::Hevc, Chroma::Yuv420, 1, 1)], vec![]);
        let viewer = caps(vec![], vec![cap(Codec::H264, Chroma::Yuv420, 1, 1)]);
        assert_eq!(choose(&host, &viewer, Mode::Office), None);
        assert!(!any_common(&host, &viewer));
    }

    #[test]
    fn scoring_follows_mode() {
        let all = vec![
            cap(Codec::Av1, Chroma::Yuv420, 8, 8),
            cap(Codec::Hevc, Chroma::Yuv420, 8, 8),
            cap(Codec::Hevc, Chroma::Yuv444, 8, 8),
            cap(Codec::H264, Chroma::Yuv420, 8, 8),
        ];
        let (h, v) = (caps(all.clone(), vec![]), caps(vec![], all));
        let pick = |m| {
            let c = choose(&h, &v, m).unwrap();
            (c.codec, c.chroma)
        };
        assert_eq!(pick(Mode::Office), (Codec::Hevc, Chroma::Yuv444));
        assert_eq!(pick(Mode::Balanced), (Codec::Av1, Chroma::Yuv420));
        assert_eq!(pick(Mode::Game), (Codec::Hevc, Chroma::Yuv420));
    }

    #[test]
    fn zero_sized_caps_are_unusable() {
        let h = caps(vec![cap(Codec::H264, Chroma::Yuv420, 0, 0)], vec![]);
        let v = caps(vec![], vec![cap(Codec::H264, Chroma::Yuv420, 8, 8)]);
        assert_eq!(choose(&h, &v, Mode::Office), None);
    }

    #[test]
    fn size_keeps_aspect_and_stays_even() {
        assert_eq!(fit_size(1920, 1080, 3840, 2160), (1920, 1080));
        assert_eq!(fit_size(5120, 2880, 3840, 2160), (3840, 2160));
        assert_eq!(fit_size(3024, 1964, 1920, 1080), (1662, 1080));
    }

    #[test]
    fn fit_area_preserves_portrait_ultrawide_and_bounds() {
        // 1440p landscape and portrait both stay 1:1 under Tier A/B (3.69 MPix, edge 4096).
        assert_eq!(fit_area(2560, 1440, 2560 * 1440, 4096, 4096, 4096), (2560, 1440));
        assert_eq!(fit_area(1440, 2560, 2560 * 1440, 4096, 4096, 4096), (1440, 2560));

        // 5120x1440 ultrawide under Tier S (8.29 MPix, edge 4096) scales cleanly to 4096x1152.
        assert_eq!(fit_area(5120, 1440, 3840 * 2160, 4096, 4096, 4096), (4096, 1152));

        // 4K under Tier B (1440p area cap) scales to 2560x1440; under Tier C -> 1920x1080.
        assert_eq!(fit_area(3840, 2160, 2560 * 1440, 4096, 4096, 4096), (2560, 1440));
        assert_eq!(fit_area(3840, 2160, 1920 * 1080, 2560, 4096, 4096), (1920, 1080));

        // Viewer window bound clamps down cleanly.
        assert_eq!(fit_area(2560, 1440, 2560 * 1440, 4096, 1920, 1080), (1920, 1080));
    }

    #[test]
    fn degrade_rung_steps_down_monotonically() {
        assert_eq!(degrade_rung_pixels(3840 * 2160, 0), 3840 * 2160);
        assert_eq!(degrade_rung_pixels(3840 * 2160, 1), 2560 * 1440);
        assert_eq!(degrade_rung_pixels(3840 * 2160, 2), 1920 * 1080);
        assert_eq!(degrade_rung_pixels(3840 * 2160, 3), 1280 * 720);
        assert_eq!(degrade_rung_pixels(2560 * 1440, 1), 1920 * 1080);
        assert_eq!(degrade_rung_pixels(2560 * 1440, 2), 1280 * 720);
        assert_eq!(degrade_rung_pixels(2560 * 1440, 3), 1280 * 720);
    }

    #[test]
    fn fps_takes_the_lowest_limit() {
        assert_eq!(choose_fps(0, Mode::Game, 120, 120, 60), 60);
        assert_eq!(choose_fps(0, Mode::Office, 120, 120, 120), 60);
        assert_eq!(choose_fps(30, Mode::Office, 120, 0, 0), 30);
    }
}
