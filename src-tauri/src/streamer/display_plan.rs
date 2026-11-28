//! What a client's display becomes on macOS, decided so it matches Windows as closely as macOS
//! allows.
//!
//! On Windows a join makes a display of `CSS size x DPR` pixels ([`windows_pixels`]) and writes a
//! DPI of `DPR x the sheet's scale`, snapped up to a Windows DPI step ([`windows_percent`]). The
//! desktop the user works on is then `pixels / (percent / 100)` points: the pixel ratio sets
//! sharpness and stream size, the scale sets how big the UI is.
//!
//! macOS has two scales, 1x and HiDPI (2x), and refuses small modes at either:
//!
//! - a 1x mode is usable only with a short side of at least [`MIN_1X_SHORT`] points and a long
//!   side of at least [`MIN_1X_LONG`] (macOS 26.7.1, M1: 450x800, 450x974, 600x800, 800x600,
//!   900x450 and 974x450 ran; 448x970, 450x790, 600x798, 798x600, 700x700, 800x448, 428x926 and
//!   640x480 were refused, and macOS fell back to some larger mode);
//! - a HiDPI mode is usable only with a short side of at least [`MIN_HIDPI_POINTS`] points (520
//!   was refused, 528 ran).
//!
//! [`macos_display_plan`] picks between two candidates, both starting from the Windows pixel size
//! (the stream Windows would send):
//!
//! - **1x**: points = pixels = the Windows pixels, grown uniformly (aspect kept, even sides) until
//!   the 1x floor holds;
//! - **HiDPI**: points = the Windows pixels / 2, grown uniformly until the HiDPI floor holds, and
//!   pixels = points x 2.
//!
//! The candidate whose points are closest to the Windows points wins, measured as
//! `|ln(w / w_win)| + |ln(h / h_win)|` (symmetric in the two sides, so a landscape display is
//! the exact transpose of its portrait twin); a tie goes to the pixels closest to Windows's, then
//! to HiDPI. Where Windows's own result can be expressed on macOS (an effective 100 % above the
//! 1x floor, or an effective 200 % above the HiDPI floor) the plan is exactly Windows.
//!
//! [`plan_table`] prints the behaviour for the devices the sheet sees most; the test
//! `the_table_is_what_was_reviewed` pins it, with `*` on every row where macOS differs from
//! Windows.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use crate::streamer::server::{MAX_DISPLAY_SCALE, MAX_EFFECTIVE_SCALE, MIN_DISPLAY_SCALE};

/// Windows's per-display DPI steps, in percent (`DPI_PERCENT_VALUES` in
/// `windows_utils/streamer/capture.rs`; a Windows-only test keeps the two equal).
pub const WINDOWS_DPI_STEPS: [u32; 12] =
    [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

/// The highest device pixel ratio a Windows join renders at.
pub const WINDOWS_MAX_DPR: f64 = 4.0;

/// The smallest short side, in points, at which macOS runs a virtual display at HiDPI.
pub const MIN_HIDPI_POINTS: u32 = 528;
/// The smallest short side, in points, of a usable 1x mode.
pub const MIN_1X_SHORT: u32 = 450;
/// The smallest long side, in points, of a usable 1x mode.
pub const MIN_1X_LONG: u32 = 800;

/// A pixel ratio snapped the way a Windows join snaps it: down to the highest DPI step at or
/// below it, between 1 and [`WINDOWS_MAX_DPR`].
pub fn windows_snap_dpr(requested: f64) -> f64 {
    if !requested.is_finite() {
        return 1.0;
    }
    let want = requested.clamp(1.0, WINDOWS_MAX_DPR);
    WINDOWS_DPI_STEPS
        .iter()
        .map(|&s| s as f64 / 100.0)
        .filter(|&r| r <= WINDOWS_MAX_DPR + 1e-9 && r <= want + 1e-6)
        .fold(1.0_f64, f64::max)
}

/// The display Windows makes for a CSS size at a snapped ratio, in pixels (`display_backing`).
pub fn windows_pixels(css: (u32, u32), dpr: f64) -> (u32, u32) {
    let side = |v: u32| ((v as f64 * dpr).round() as u32).clamp(2, 16384) & !1;
    (side(css.0), side(css.1))
}

/// The DPI Windows ends up at for a snapped ratio and the sheet's scale: `effective_display_scale`
/// (clamped like the join clamps the sheet's value), then `set_display_scale_owned`, which takes
/// the first step at or above it.
pub fn windows_percent(dpr: f64, scale: u32) -> u32 {
    let base = scale.clamp(MIN_DISPLAY_SCALE, MAX_DISPLAY_SCALE);
    let effective =
        ((dpr * base as f64).round() as u32).clamp(MIN_DISPLAY_SCALE, MAX_EFFECTIVE_SCALE);
    let want = effective.clamp(100, 500);
    WINDOWS_DPI_STEPS
        .iter()
        .copied()
        .find(|&p| p >= want)
        .unwrap_or(WINDOWS_DPI_STEPS[WINDOWS_DPI_STEPS.len() - 1])
}

/// Grow `dims` by one factor until the short side is at least `min_short` and the long side at
/// least `min_long`. Sides stay even (nearest even value, never below their floor); a size that
/// already meets both floors is returned unchanged. Symmetric: the transpose of a grown size is
/// the grown transpose.
pub fn grow_to_floor(dims: (u32, u32), min_short: u32, min_long: u32) -> (u32, u32) {
    grow_exact(dims, (dims.0 as f64, dims.1 as f64), min_short, min_long)
}

/// [`grow_to_floor`] for a size that was rounded from `exact`: whether it needs growing is
/// judged on the rounded size, and the growth is taken from the exact one. A size held at the
/// floor is then the same at every ratio (the floor times the client's own aspect), instead of
/// jittering by a pixel or two with how `CSS x DPR` happened to round.
fn grow_exact(
    (w, h): (u32, u32),
    (ew, eh): (f64, f64),
    min_short: u32,
    min_long: u32,
) -> (u32, u32) {
    let (short, long) = (w.min(h), w.max(h));
    if short == 0 || (short >= min_short && long >= min_long) {
        return (w, h);
    }
    let (es, el) = (ew.min(eh), ew.max(eh));
    let factor = (min_short as f64 / es).max(min_long as f64 / el);
    let grow = |v: f64, floor: u32| {
        let scaled = v * factor;
        (((scaled / 2.0).round() as u32) * 2).max(floor)
    };
    if ew <= eh {
        (grow(ew, min_short), grow(eh, min_long))
    } else {
        (grow(ew, min_long), grow(eh, min_short))
    }
}

/// A 1x display's points (= pixels) for a requested size: the request grown to the 1x floor.
pub fn points_1x(pixels: (u32, u32)) -> (u32, u32) {
    grow_to_floor(pixels, MIN_1X_SHORT, MIN_1X_LONG)
}

/// A HiDPI display's points for a requested size in pixels: half of it, grown to the HiDPI floor.
pub fn points_2x(pixels: (u32, u32)) -> (u32, u32) {
    grow_to_floor((pixels.0 / 2, pixels.1 / 2), MIN_HIDPI_POINTS, 0)
}

/// One way macOS can run a display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MacosMode {
    pub hidpi: bool,
    /// What the desktop is, in points.
    pub points: (u32, u32),
    /// What the display renders and the stream carries.
    pub pixels: (u32, u32),
}

/// The 1x and the HiDPI way to run the display Windows would make for `css` at the (snapped)
/// ratio `dpr`. Both start from Windows's pixels; one that is below its floor grows by the
/// client's exact aspect (see [`grow_exact`]).
pub fn candidates(css: (u32, u32), dpr: f64) -> [MacosMode; 2] {
    let px = windows_pixels(css, dpr);
    let exact = (css.0 as f64 * dpr, css.1 as f64 * dpr);
    let one = grow_exact(px, exact, MIN_1X_SHORT, MIN_1X_LONG);
    let two = grow_exact(
        (px.0 / 2, px.1 / 2),
        (exact.0 / 2.0, exact.1 / 2.0),
        MIN_HIDPI_POINTS,
        0,
    );
    [
        MacosMode {
            hidpi: false,
            points: one,
            pixels: one,
        },
        MacosMode {
            hidpi: true,
            points: two,
            pixels: (two.0 * 2, two.1 * 2),
        },
    ]
}

/// What a join's display is on Windows and what it becomes on macOS.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisplayPlan {
    /// The ratio the plan was made for, snapped like Windows snaps it.
    pub dpr: f64,
    pub windows_pixels: (u32, u32),
    /// The DPI Windows writes, in percent.
    pub windows_percent: u32,
    /// The desktop Windows shows, in points: `windows_pixels / (windows_percent / 100)`.
    pub windows_points: (u32, u32),
    pub hidpi: bool,
    pub points: (u32, u32),
    pub pixels: (u32, u32),
}

impl DisplayPlan {
    pub fn mode(&self) -> MacosMode {
        MacosMode {
            hidpi: self.hidpi,
            points: self.points,
            pixels: self.pixels,
        }
    }

    /// The display scale macOS runs at, in the units the session records a scale in: 200 for
    /// HiDPI, 100 for 1x. `hidpi_for_percent` reads it back.
    pub fn scale_percent(&self) -> u32 {
        if self.hidpi {
            200
        } else {
            100
        }
    }

    /// Whether this is exactly what Windows does (same pixels, same points).
    pub fn matches_windows(&self) -> bool {
        self.pixels == self.windows_pixels && self.points == self.windows_points
    }
}

/// The HiDPI flag a recorded macOS display scale stands for (see [`DisplayPlan::scale_percent`]).
pub fn hidpi_for_percent(percent: u32) -> bool {
    percent >= 200
}

fn log_distance(a: (u32, u32), b: (u32, u32)) -> f64 {
    let side = |x: u32, y: u32| (x.max(1) as f64 / y.max(1) as f64).ln().abs();
    side(a.0, b.0) + side(a.1, b.1)
}

/// What Windows does for `css` at the snapped ratio `dpr` and the sheet's `scale`:
/// `(pixels, percent, points)`.
pub fn windows_display(css: (u32, u32), dpr: f64, scale: u32) -> ((u32, u32), u32, (u32, u32)) {
    let pixels = windows_pixels(css, dpr);
    let percent = windows_percent(dpr, scale);
    let to_points = |v: u32| ((v as f64 * 100.0 / percent as f64).round() as u32).max(1);
    (pixels, percent, (to_points(pixels.0), to_points(pixels.1)))
}

/// The better of the candidates that stream at most `at_most` pixels (both sides): closest
/// points to Windows's, then closest pixels, then HiDPI. `None` when no candidate is that small.
fn closest(
    candidates: &[MacosMode; 2],
    windows_points: (u32, u32),
    windows_pixels: (u32, u32),
    at_most: (u32, u32),
) -> Option<MacosMode> {
    const EPS: f64 = 1e-9;
    let key = |m: &MacosMode| {
        (
            log_distance(m.points, windows_points),
            log_distance(m.pixels, windows_pixels),
        )
    };
    candidates
        .iter()
        .filter(|m| m.pixels.0 <= at_most.0 && m.pixels.1 <= at_most.1)
        .copied()
        .reduce(|a, b| {
            let (ka, kb) = (key(&a), key(&b));
            let a_wins = if (ka.0 - kb.0).abs() > EPS {
                ka.0 < kb.0
            } else if (ka.1 - kb.1).abs() > EPS {
                ka.1 < kb.1
            } else {
                a.hidpi
            };
            if a_wins {
                a
            } else {
                b
            }
        })
}

/// The display a join makes on macOS for a client's CSS size, its pixel ratio (raw or snapped;
/// it is snapped here the Windows way) and the sheet's scale (percent).
///
/// The candidate closest to Windows (see the module docs), with one constraint: a lower ratio
/// never streams more pixels than a higher one at the same scale, as on Windows. Closest alone
/// breaks that where a lower ratio is held up to the HiDPI floor (a 360x800 phone at 50 % would
/// run HiDPI at 1056x2348 at 2.25x and 1x at 900x2000 at 2.5x), so the plan is made from the top
/// of Windows's ratio steps down to the one asked for, each taking the closest candidate no larger
/// than the step above it. Windows's own result, where macOS can run it, always qualifies (every
/// candidate at a higher ratio streams at least Windows's pixels at a lower one), so it is never
/// given up for this.
pub fn macos_display_plan(css: (u32, u32), dpr: f64, scale: u32) -> DisplayPlan {
    let dpr = windows_snap_dpr(dpr);
    let mut above: Option<MacosMode> = None;
    for r in WINDOWS_DPI_STEPS.iter().rev().map(|&s| s as f64 / 100.0) {
        if r < dpr - 1e-9 {
            break;
        }
        let (px, _, pts) = windows_display(css, r, scale);
        let c = candidates(css, r);
        let at_most = above.map_or((u32::MAX, u32::MAX), |m| m.pixels);
        let m = closest(&c, pts, px, at_most).unwrap_or_else(|| {
            // only where rounding at the HiDPI floor makes one candidate a pixel larger than the
            // same kind one step up: that one, trimmed to the step above (both run, so it does)
            let up = above.expect("the top step is unconstrained");
            let same = if up.hidpi { c[1] } else { c[0] };
            let pixels = (
                same.pixels.0.min(up.pixels.0),
                same.pixels.1.min(up.pixels.1),
            );
            let points = if up.hidpi {
                (pixels.0 / 2, pixels.1 / 2)
            } else {
                pixels
            };
            MacosMode {
                hidpi: up.hidpi,
                points,
                pixels,
            }
        });
        above = Some(m);
    }
    let chosen = above.unwrap_or(candidates(css, 1.0)[0]);
    let (windows_pixels, windows_percent, windows_points) = windows_display(css, dpr, scale);
    DisplayPlan {
        dpr,
        windows_pixels,
        windows_percent,
        windows_points,
        hidpi: chosen.hidpi,
        points: chosen.points,
        pixels: chosen.pixels,
    }
}

/// The largest pixel size any plan for this CSS size can ask for, at any ratio up to `max_dpr`
/// and any scale: what a display must be able to grow to without being made again. A display's
/// candidates do not depend on the scale, so this is the largest candidate over the ratios.
pub fn max_reachable_pixels(css: (u32, u32), max_dpr: f64) -> (u32, u32) {
    let cap = windows_snap_dpr(max_dpr);
    let mut most = (0u32, 0u32);
    for r in WINDOWS_DPI_STEPS.iter().map(|&s| s as f64 / 100.0) {
        if r > cap + 1e-9 {
            break;
        }
        for m in candidates(css, r) {
            most = (most.0.max(m.pixels.0), most.1.max(m.pixels.1));
        }
    }
    most
}

/// What a scale-only edit costs a live display, from the plans before and after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScaleChange {
    /// Same mode: nothing to write.
    Nothing,
    /// Same pixels, other HiDPI flag: the display flips in place and the stream keeps its size.
    Live,
    /// The pixel size moves: the capture and the encoder have to be rebuilt at the new size.
    Rebuild,
}

pub fn scale_change(old: &DisplayPlan, new: &DisplayPlan) -> ScaleChange {
    if old.pixels != new.pixels {
        ScaleChange::Rebuild
    } else if old.hidpi != new.hidpi {
        ScaleChange::Live
    } else {
        ScaleChange::Nothing
    }
}

/// The devices, ratios and scales the pinned table covers (portrait; landscape is the exact
/// transpose, which `landscape_is_the_transpose_of_portrait` holds for every size).
pub const TABLE_DEVICES: [(u32, u32); 5] = [
    (428, 926),
    (375, 667),
    (390, 844),
    (834, 1194),
    (1024, 1366),
];
pub const TABLE_DPRS: [f64; 4] = [1.0, 1.5, 2.0, 3.0];
/// 250 and 300 are past the sheet's 200 % ceiling and clamp to it, as on Windows.
pub const TABLE_SCALES: [u32; 7] = [100, 125, 150, 175, 200, 250, 300];

/// One row per plan for `devices` x [`TABLE_DPRS`] x [`TABLE_SCALES`]. `*` marks a row where
/// macOS is not exactly Windows.
pub fn plan_table(devices: &[(u32, u32)]) -> String {
    let mut out = String::from(
        "css        dpr  scale | windows: pixels  pct  points     | macos: points     pixels\n",
    );
    let wxh = |d: (u32, u32)| format!("{}x{}", d.0, d.1);
    for &css in devices {
        for dpr in TABLE_DPRS {
            for scale in TABLE_SCALES {
                let p = macos_display_plan(css, dpr, scale);
                let row = format!(
                    "{:<10} {:<4} {:<5} | {:<16} {:>4} {:<10} | {} {:<10} {:<10} {}",
                    wxh(css),
                    dpr,
                    scale,
                    wxh(p.windows_pixels),
                    p.windows_percent,
                    wxh(p.windows_points),
                    if p.hidpi { "2x" } else { "1x" },
                    wxh(p.points),
                    wxh(p.pixels),
                    if p.matches_windows() { "" } else { "*" },
                );
                out.push_str(row.trim_end());
                out.push('\n');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCALES: [u32; 8] = [25, 50, 75, 100, 125, 150, 175, 200];
    const DPRS: [f64; 13] = [
        1.0, 1.25, 1.5, 1.75, 2.0, 2.25, 2.5, 2.625, 3.0, 3.5, 4.0, 0.5, 9.0,
    ];

    fn devices() -> Vec<(u32, u32)> {
        let mut d: Vec<(u32, u32)> = TABLE_DEVICES.to_vec();
        d.extend([
            (320, 568),
            (360, 800),
            (412, 915),
            (768, 1024),
            (800, 1280),
            (1280, 800),
        ]);
        d.extend([
            (1920, 1080),
            (2560, 1440),
            (1366, 768),
            (600, 600),
            (300, 200),
        ]);
        let transposed: Vec<(u32, u32)> = d.iter().map(|&(w, h)| (h, w)).collect();
        d.extend(transposed);
        d
    }

    /// Every CSS size on a coarse grid, for the properties that must hold for any client.
    fn grid() -> Vec<(u32, u32)> {
        let mut d = Vec::new();
        for w in (280..1500).step_by(29) {
            for h in (280..1500).step_by(31) {
                d.push((w, h));
            }
        }
        d
    }

    fn usable(m: &MacosMode) -> bool {
        let (s, l) = (m.points.0.min(m.points.1), m.points.0.max(m.points.1));
        if m.hidpi {
            s >= MIN_HIDPI_POINTS && m.pixels == (m.points.0 * 2, m.points.1 * 2)
        } else {
            s >= MIN_1X_SHORT && l >= MIN_1X_LONG && m.pixels == m.points
        }
    }

    #[test]
    fn the_steps_are_windows_own() {
        #[cfg(windows)]
        assert_eq!(
            WINDOWS_DPI_STEPS,
            crate::windows_utils::streamer::capture::DPI_PERCENT_VALUES
        );
        assert_eq!(windows_snap_dpr(2.625), 2.5);
        assert_eq!(windows_snap_dpr(3.0), 3.0);
        assert_eq!(windows_snap_dpr(1.1), 1.0);
        assert_eq!(windows_snap_dpr(9.0), 4.0);
        assert_eq!(windows_snap_dpr(f64::NAN), 1.0);
        // the effective scale rounds up to a step, as `set_display_scale_owned` does
        assert_eq!(windows_percent(3.0, 125), 400);
        assert_eq!(windows_percent(1.0, 25), 100);
        assert_eq!(
            windows_percent(2.0, 300),
            400,
            "the sheet's scale is clamped to 200"
        );
        assert_eq!(windows_percent(4.0, 200), 500);
    }

    /// The four cases the design was checked against by hand.
    #[test]
    fn an_iphone_gets_what_was_worked_out() {
        let css = (428, 926);
        let p = macos_display_plan(css, 1.0, 100);
        assert_eq!(
            (p.hidpi, p.points, p.pixels),
            (false, (450, 974), (450, 974))
        );
        let p = macos_display_plan(css, 2.0, 100);
        assert_eq!(
            (p.hidpi, p.points, p.pixels),
            (true, (528, 1142), (1056, 2284))
        );
        let p = macos_display_plan(css, 3.0, 100);
        assert_eq!(
            (p.hidpi, p.points, p.pixels),
            (true, (642, 1389), (1284, 2778))
        );
        assert_eq!(p.pixels, p.windows_pixels, "the stream Windows sends");
        let p = macos_display_plan(css, 1.0, 200);
        assert_eq!(
            (p.hidpi, p.points, p.pixels),
            (false, (450, 974), (450, 974))
        );
    }

    #[test]
    fn every_plan_is_a_mode_macos_will_run() {
        for css in devices().into_iter().chain(grid()) {
            for dpr in DPRS {
                for scale in SCALES {
                    let p = macos_display_plan(css, dpr, scale);
                    assert!(usable(&p.mode()), "{css:?} dpr {dpr} scale {scale}: {p:?}");
                    assert_eq!((p.pixels.0 % 2, p.pixels.1 % 2), (0, 0), "{p:?}");
                }
            }
        }
    }

    /// Wherever Windows's own result is a mode macOS can run, macOS is Windows exactly.
    #[test]
    fn a_result_macos_can_express_is_exactly_windows() {
        let mut checked = 0;
        for css in devices() {
            for dpr in DPRS {
                for scale in SCALES {
                    let p = macos_display_plan(css, dpr, scale);
                    let at_1x =
                        p.windows_percent == 100 && points_1x(p.windows_pixels) == p.windows_pixels;
                    let at_2x = p.windows_percent == 200
                        && p.windows_pixels.0.is_multiple_of(4)
                        && p.windows_pixels.1.is_multiple_of(4)
                        && points_2x(p.windows_pixels)
                            == (p.windows_pixels.0 / 2, p.windows_pixels.1 / 2);
                    if at_1x || at_2x {
                        checked += 1;
                        assert!(
                            p.matches_windows(),
                            "{css:?} dpr {dpr} scale {scale}: {p:?}"
                        );
                        assert_eq!(p.hidpi, at_2x, "{p:?}");
                    }
                }
            }
        }
        assert!(checked > 50, "only {checked} cases were expressible");
    }

    /// A higher pixel ratio never streams fewer pixels, whatever the scale.
    #[test]
    fn a_higher_ratio_never_shrinks_the_stream() {
        let mut ratios: Vec<f64> = DPRS.to_vec();
        ratios.sort_by(|a, b| a.partial_cmp(b).unwrap());
        for css in devices().into_iter().chain(grid()) {
            for scale in SCALES {
                let mut last: Option<DisplayPlan> = None;
                for &dpr in &ratios {
                    let p = macos_display_plan(css, dpr, scale);
                    if let Some(l) = last {
                        assert!(
                            p.pixels.0 >= l.pixels.0 && p.pixels.1 >= l.pixels.1,
                            "{css:?} scale {scale}: dpr {} -> {:?}, dpr {dpr} -> {:?}",
                            l.dpr,
                            l.pixels,
                            p.pixels
                        );
                    }
                    last = Some(p);
                }
            }
        }
    }

    /// A higher scale never makes the UI smaller: the desktop never gains points.
    #[test]
    fn a_higher_scale_never_shrinks_the_ui() {
        for css in devices().into_iter().chain(grid()) {
            for dpr in DPRS {
                let mut last: Option<(u32, DisplayPlan)> = None;
                for scale in SCALES {
                    let p = macos_display_plan(css, dpr, scale);
                    if let Some((ls, l)) = last {
                        assert!(
                            p.points.0 <= l.points.0 && p.points.1 <= l.points.1,
                            "{css:?} dpr {dpr}: scale {ls} -> {:?}, scale {scale} -> {:?}",
                            l.points,
                            p.points
                        );
                    }
                    last = Some((scale, p));
                }
            }
        }
    }

    #[test]
    fn landscape_is_the_transpose_of_portrait() {
        let t = |d: (u32, u32)| (d.1, d.0);
        for css in devices().into_iter().chain(grid()) {
            for dpr in DPRS {
                for scale in SCALES {
                    let a = macos_display_plan(css, dpr, scale);
                    let b = macos_display_plan(t(css), dpr, scale);
                    assert_eq!(b.hidpi, a.hidpi, "{css:?} dpr {dpr} scale {scale}");
                    assert_eq!(b.points, t(a.points), "{css:?} dpr {dpr} scale {scale}");
                    assert_eq!(b.pixels, t(a.pixels), "{css:?} dpr {dpr} scale {scale}");
                    assert_eq!(b.windows_pixels, t(a.windows_pixels));
                }
            }
        }
    }

    /// The plan is the closer candidate by the rule in the module docs, except where the closer
    /// one would stream more pixels than the plan one ratio step up.
    #[test]
    fn the_plan_is_the_closer_candidate() {
        let mut constrained = 0;
        for css in devices().into_iter().chain(grid()) {
            for dpr in DPRS {
                for scale in SCALES {
                    let p = macos_display_plan(css, dpr, scale);
                    assert_eq!(macos_display_plan(css, dpr, scale), p, "deterministic");
                    let c = candidates(css, p.dpr);
                    let free =
                        closest(&c, p.windows_points, p.windows_pixels, (u32::MAX, u32::MAX))
                            .unwrap();
                    if free != p.mode() {
                        constrained += 1;
                        let higher = WINDOWS_DPI_STEPS
                            .iter()
                            .map(|&s| s as f64 / 100.0)
                            .find(|&r| r > p.dpr + 1e-9)
                            .expect("the top step is never constrained");
                        let above = macos_display_plan(css, higher, scale);
                        assert!(
                            free.pixels.0 > above.pixels.0 || free.pixels.1 > above.pixels.1,
                            "{p:?} skipped {free:?} with {above:?} above it"
                        );
                    }
                }
            }
        }
        assert!(constrained > 0);
    }

    #[test]
    fn growth_keeps_the_aspect_and_meets_the_floor() {
        assert_eq!(points_1x((428, 926)), (450, 974));
        assert_eq!(points_1x((926, 428)), (974, 450));
        assert_eq!(points_1x((375, 667)), (450, 800));
        assert_eq!(points_1x((640, 480)), (800, 600));
        assert_eq!(points_1x((700, 700)), (800, 800));
        assert_eq!(points_1x((900, 450)), (900, 450), "usable as it is");
        assert_eq!(points_2x((856, 1852)), (528, 1142));
        assert_eq!(points_2x((1852, 856)), (1142, 528));
        assert_eq!(points_2x((1056, 2284)), (528, 1142));
        assert_eq!(points_2x((2568, 5556)), (1284, 2778));
    }

    #[test]
    fn a_display_can_grow_to_every_plan_without_being_made_again() {
        for css in devices() {
            let most = max_reachable_pixels(css, 3.0);
            for dpr in DPRS.iter().copied().filter(|&d| d <= 3.0) {
                for scale in SCALES {
                    let p = macos_display_plan(css, dpr, scale);
                    assert!(
                        p.pixels.0 <= most.0 && p.pixels.1 <= most.1,
                        "{p:?} > {most:?}"
                    );
                }
            }
        }
        assert_eq!(max_reachable_pixels((428, 926), 1.0), (1056, 2284));
        assert_eq!(max_reachable_pixels((428, 926), 3.0), (1284, 2778));
    }

    /// A scale edit rebuilds the stream exactly when the pixel size moves.
    #[test]
    fn a_scale_edit_rebuilds_only_when_the_pixels_move() {
        let css = (428, 926);
        // 1x 450x974 either way
        let a = macos_display_plan(css, 1.0, 100);
        let b = macos_display_plan(css, 1.0, 150);
        assert_eq!(scale_change(&a, &b), ScaleChange::Nothing);
        // 2x 1056x2284 -> 1x 856x1852
        let a = macos_display_plan(css, 2.0, 100);
        let b = macos_display_plan(css, 2.0, 50);
        assert_eq!((b.hidpi, b.pixels), (false, (856, 1852)));
        assert_eq!(scale_change(&a, &b), ScaleChange::Rebuild);
        for css in devices() {
            for dpr in DPRS {
                for s in SCALES {
                    for t in SCALES {
                        let (a, b) = (
                            macos_display_plan(css, dpr, s),
                            macos_display_plan(css, dpr, t),
                        );
                        let want = if a.pixels != b.pixels {
                            ScaleChange::Rebuild
                        } else if a.hidpi != b.hidpi {
                            ScaleChange::Live
                        } else {
                            ScaleChange::Nothing
                        };
                        assert_eq!(scale_change(&a, &b), want);
                    }
                }
            }
        }
    }

    #[test]
    fn the_recorded_scale_reads_back_as_the_plan_flag() {
        for css in devices() {
            for dpr in DPRS {
                let p = macos_display_plan(css, dpr, 100);
                assert_eq!(hidpi_for_percent(p.scale_percent()), p.hidpi);
            }
        }
    }

    /// The whole table, as reviewed. A change to the rule shows up here as a diff of rows.
    #[test]
    fn the_table_is_what_was_reviewed() {
        let now = plan_table(&TABLE_DEVICES);
        if now != REVIEWED_TABLE {
            println!("{now}");
        }
        assert!(
            now == REVIEWED_TABLE,
            "the plan table changed; review the printed table and update REVIEWED_TABLE"
        );
    }

    /// Portrait only: every landscape row is the transpose (`landscape_is_the_transpose_of_portrait`).
    const REVIEWED_TABLE: &str = r"css        dpr  scale | windows: pixels  pct  points     | macos: points     pixels
428x926    1    100   | 428x926           100 428x926    | 1x 450x974    450x974    *
428x926    1    125   | 428x926           125 342x741    | 1x 450x974    450x974    *
428x926    1    150   | 428x926           150 285x617    | 1x 450x974    450x974    *
428x926    1    175   | 428x926           175 245x529    | 1x 450x974    450x974    *
428x926    1    200   | 428x926           200 214x463    | 1x 450x974    450x974    *
428x926    1    250   | 428x926           200 214x463    | 1x 450x974    450x974    *
428x926    1    300   | 428x926           200 214x463    | 1x 450x974    450x974    *
428x926    1.5  100   | 642x1388          150 428x925    | 2x 528x1142   1056x2284  *
428x926    1.5  125   | 642x1388          200 321x694    | 2x 528x1142   1056x2284  *
428x926    1.5  150   | 642x1388          225 285x617    | 2x 528x1142   1056x2284  *
428x926    1.5  175   | 642x1388          300 214x463    | 2x 528x1142   1056x2284  *
428x926    1.5  200   | 642x1388          300 214x463    | 2x 528x1142   1056x2284  *
428x926    1.5  250   | 642x1388          300 214x463    | 2x 528x1142   1056x2284  *
428x926    1.5  300   | 642x1388          300 214x463    | 2x 528x1142   1056x2284  *
428x926    2    100   | 856x1852          200 428x926    | 2x 528x1142   1056x2284  *
428x926    2    125   | 856x1852          250 342x741    | 2x 528x1142   1056x2284  *
428x926    2    150   | 856x1852          300 285x617    | 2x 528x1142   1056x2284  *
428x926    2    175   | 856x1852          350 245x529    | 2x 528x1142   1056x2284  *
428x926    2    200   | 856x1852          400 214x463    | 2x 528x1142   1056x2284  *
428x926    2    250   | 856x1852          400 214x463    | 2x 528x1142   1056x2284  *
428x926    2    300   | 856x1852          400 214x463    | 2x 528x1142   1056x2284  *
428x926    3    100   | 1284x2778         300 428x926    | 2x 642x1389   1284x2778  *
428x926    3    125   | 1284x2778         400 321x695    | 2x 642x1389   1284x2778  *
428x926    3    150   | 1284x2778         450 285x617    | 2x 642x1389   1284x2778  *
428x926    3    175   | 1284x2778         500 257x556    | 2x 642x1389   1284x2778  *
428x926    3    200   | 1284x2778         500 257x556    | 2x 642x1389   1284x2778  *
428x926    3    250   | 1284x2778         500 257x556    | 2x 642x1389   1284x2778  *
428x926    3    300   | 1284x2778         500 257x556    | 2x 642x1389   1284x2778  *
375x667    1    100   | 374x666           100 374x666    | 1x 450x800    450x800    *
375x667    1    125   | 374x666           125 299x533    | 1x 450x800    450x800    *
375x667    1    150   | 374x666           150 249x444    | 1x 450x800    450x800    *
375x667    1    175   | 374x666           175 214x381    | 1x 450x800    450x800    *
375x667    1    200   | 374x666           200 187x333    | 1x 450x800    450x800    *
375x667    1    250   | 374x666           200 187x333    | 1x 450x800    450x800    *
375x667    1    300   | 374x666           200 187x333    | 1x 450x800    450x800    *
375x667    1.5  100   | 562x1000          150 375x667    | 2x 528x940    1056x1880  *
375x667    1.5  125   | 562x1000          200 281x500    | 2x 528x940    1056x1880  *
375x667    1.5  150   | 562x1000          225 250x444    | 2x 528x940    1056x1880  *
375x667    1.5  175   | 562x1000          300 187x333    | 2x 528x940    1056x1880  *
375x667    1.5  200   | 562x1000          300 187x333    | 2x 528x940    1056x1880  *
375x667    1.5  250   | 562x1000          300 187x333    | 2x 528x940    1056x1880  *
375x667    1.5  300   | 562x1000          300 187x333    | 2x 528x940    1056x1880  *
375x667    2    100   | 750x1334          200 375x667    | 2x 528x940    1056x1880  *
375x667    2    125   | 750x1334          250 300x534    | 2x 528x940    1056x1880  *
375x667    2    150   | 750x1334          300 250x445    | 2x 528x940    1056x1880  *
375x667    2    175   | 750x1334          350 214x381    | 2x 528x940    1056x1880  *
375x667    2    200   | 750x1334          400 188x334    | 2x 528x940    1056x1880  *
375x667    2    250   | 750x1334          400 188x334    | 2x 528x940    1056x1880  *
375x667    2    300   | 750x1334          400 188x334    | 2x 528x940    1056x1880  *
375x667    3    100   | 1124x2000         300 375x667    | 2x 562x1000   1124x2000  *
375x667    3    125   | 1124x2000         400 281x500    | 2x 562x1000   1124x2000  *
375x667    3    150   | 1124x2000         450 250x444    | 2x 562x1000   1124x2000  *
375x667    3    175   | 1124x2000         500 225x400    | 2x 562x1000   1124x2000  *
375x667    3    200   | 1124x2000         500 225x400    | 2x 562x1000   1124x2000  *
375x667    3    250   | 1124x2000         500 225x400    | 2x 562x1000   1124x2000  *
375x667    3    300   | 1124x2000         500 225x400    | 2x 562x1000   1124x2000  *
390x844    1    100   | 390x844           100 390x844    | 1x 450x974    450x974    *
390x844    1    125   | 390x844           125 312x675    | 1x 450x974    450x974    *
390x844    1    150   | 390x844           150 260x563    | 1x 450x974    450x974    *
390x844    1    175   | 390x844           175 223x482    | 1x 450x974    450x974    *
390x844    1    200   | 390x844           200 195x422    | 1x 450x974    450x974    *
390x844    1    250   | 390x844           200 195x422    | 1x 450x974    450x974    *
390x844    1    300   | 390x844           200 195x422    | 1x 450x974    450x974    *
390x844    1.5  100   | 584x1266          150 389x844    | 2x 528x1142   1056x2284  *
390x844    1.5  125   | 584x1266          200 292x633    | 2x 528x1142   1056x2284  *
390x844    1.5  150   | 584x1266          225 260x563    | 2x 528x1142   1056x2284  *
390x844    1.5  175   | 584x1266          300 195x422    | 2x 528x1142   1056x2284  *
390x844    1.5  200   | 584x1266          300 195x422    | 2x 528x1142   1056x2284  *
390x844    1.5  250   | 584x1266          300 195x422    | 2x 528x1142   1056x2284  *
390x844    1.5  300   | 584x1266          300 195x422    | 2x 528x1142   1056x2284  *
390x844    2    100   | 780x1688          200 390x844    | 2x 528x1142   1056x2284  *
390x844    2    125   | 780x1688          250 312x675    | 2x 528x1142   1056x2284  *
390x844    2    150   | 780x1688          300 260x563    | 2x 528x1142   1056x2284  *
390x844    2    175   | 780x1688          350 223x482    | 2x 528x1142   1056x2284  *
390x844    2    200   | 780x1688          400 195x422    | 2x 528x1142   1056x2284  *
390x844    2    250   | 780x1688          400 195x422    | 2x 528x1142   1056x2284  *
390x844    2    300   | 780x1688          400 195x422    | 2x 528x1142   1056x2284  *
390x844    3    100   | 1170x2532         300 390x844    | 2x 585x1266   1170x2532  *
390x844    3    125   | 1170x2532         400 293x633    | 2x 585x1266   1170x2532  *
390x844    3    150   | 1170x2532         450 260x563    | 2x 585x1266   1170x2532  *
390x844    3    175   | 1170x2532         500 234x506    | 2x 585x1266   1170x2532  *
390x844    3    200   | 1170x2532         500 234x506    | 2x 585x1266   1170x2532  *
390x844    3    250   | 1170x2532         500 234x506    | 2x 585x1266   1170x2532  *
390x844    3    300   | 1170x2532         500 234x506    | 2x 585x1266   1170x2532  *
834x1194   1    100   | 834x1194          100 834x1194   | 1x 834x1194   834x1194
834x1194   1    125   | 834x1194          125 667x955    | 1x 834x1194   834x1194   *
834x1194   1    150   | 834x1194          150 556x796    | 2x 528x756    1056x1512  *
834x1194   1    175   | 834x1194          175 477x682    | 2x 528x756    1056x1512  *
834x1194   1    200   | 834x1194          200 417x597    | 2x 528x756    1056x1512  *
834x1194   1    250   | 834x1194          200 417x597    | 2x 528x756    1056x1512  *
834x1194   1    300   | 834x1194          200 417x597    | 2x 528x756    1056x1512  *
834x1194   1.5  100   | 1250x1790         150 833x1193   | 2x 625x895    1250x1790  *
834x1194   1.5  125   | 1250x1790         200 625x895    | 2x 625x895    1250x1790
834x1194   1.5  150   | 1250x1790         225 556x796    | 2x 625x895    1250x1790  *
834x1194   1.5  175   | 1250x1790         300 417x597    | 2x 625x895    1250x1790  *
834x1194   1.5  200   | 1250x1790         300 417x597    | 2x 625x895    1250x1790  *
834x1194   1.5  250   | 1250x1790         300 417x597    | 2x 625x895    1250x1790  *
834x1194   1.5  300   | 1250x1790         300 417x597    | 2x 625x895    1250x1790  *
834x1194   2    100   | 1668x2388         200 834x1194   | 2x 834x1194   1668x2388
834x1194   2    125   | 1668x2388         250 667x955    | 2x 834x1194   1668x2388  *
834x1194   2    150   | 1668x2388         300 556x796    | 2x 834x1194   1668x2388  *
834x1194   2    175   | 1668x2388         350 477x682    | 2x 834x1194   1668x2388  *
834x1194   2    200   | 1668x2388         400 417x597    | 2x 834x1194   1668x2388  *
834x1194   2    250   | 1668x2388         400 417x597    | 2x 834x1194   1668x2388  *
834x1194   2    300   | 1668x2388         400 417x597    | 2x 834x1194   1668x2388  *
834x1194   3    100   | 2502x3582         300 834x1194   | 2x 1251x1791  2502x3582  *
834x1194   3    125   | 2502x3582         400 626x896    | 2x 1251x1791  2502x3582  *
834x1194   3    150   | 2502x3582         450 556x796    | 2x 1251x1791  2502x3582  *
834x1194   3    175   | 2502x3582         500 500x716    | 2x 1251x1791  2502x3582  *
834x1194   3    200   | 2502x3582         500 500x716    | 2x 1251x1791  2502x3582  *
834x1194   3    250   | 2502x3582         500 500x716    | 2x 1251x1791  2502x3582  *
834x1194   3    300   | 2502x3582         500 500x716    | 2x 1251x1791  2502x3582  *
1024x1366  1    100   | 1024x1366         100 1024x1366  | 1x 1024x1366  1024x1366
1024x1366  1    125   | 1024x1366         125 819x1093   | 1x 1024x1366  1024x1366  *
1024x1366  1    150   | 1024x1366         150 683x911    | 2x 528x704    1056x1408  *
1024x1366  1    175   | 1024x1366         175 585x781    | 2x 528x704    1056x1408  *
1024x1366  1    200   | 1024x1366         200 512x683    | 2x 528x704    1056x1408  *
1024x1366  1    250   | 1024x1366         200 512x683    | 2x 528x704    1056x1408  *
1024x1366  1    300   | 1024x1366         200 512x683    | 2x 528x704    1056x1408  *
1024x1366  1.5  100   | 1536x2048         150 1024x1365  | 2x 768x1024   1536x2048  *
1024x1366  1.5  125   | 1536x2048         200 768x1024   | 2x 768x1024   1536x2048
1024x1366  1.5  150   | 1536x2048         225 683x910    | 2x 768x1024   1536x2048  *
1024x1366  1.5  175   | 1536x2048         300 512x683    | 2x 768x1024   1536x2048  *
1024x1366  1.5  200   | 1536x2048         300 512x683    | 2x 768x1024   1536x2048  *
1024x1366  1.5  250   | 1536x2048         300 512x683    | 2x 768x1024   1536x2048  *
1024x1366  1.5  300   | 1536x2048         300 512x683    | 2x 768x1024   1536x2048  *
1024x1366  2    100   | 2048x2732         200 1024x1366  | 2x 1024x1366  2048x2732
1024x1366  2    125   | 2048x2732         250 819x1093   | 2x 1024x1366  2048x2732  *
1024x1366  2    150   | 2048x2732         300 683x911    | 2x 1024x1366  2048x2732  *
1024x1366  2    175   | 2048x2732         350 585x781    | 2x 1024x1366  2048x2732  *
1024x1366  2    200   | 2048x2732         400 512x683    | 2x 1024x1366  2048x2732  *
1024x1366  2    250   | 2048x2732         400 512x683    | 2x 1024x1366  2048x2732  *
1024x1366  2    300   | 2048x2732         400 512x683    | 2x 1024x1366  2048x2732  *
1024x1366  3    100   | 3072x4098         300 1024x1366  | 2x 1536x2049  3072x4098  *
1024x1366  3    125   | 3072x4098         400 768x1025   | 2x 1536x2049  3072x4098  *
1024x1366  3    150   | 3072x4098         450 683x911    | 2x 1536x2049  3072x4098  *
1024x1366  3    175   | 3072x4098         500 614x820    | 2x 1536x2049  3072x4098  *
1024x1366  3    200   | 3072x4098         500 614x820    | 2x 1536x2049  3072x4098  *
1024x1366  3    250   | 3072x4098         500 614x820    | 2x 1536x2049  3072x4098  *
1024x1366  3    300   | 3072x4098         500 614x820    | 2x 1536x2049  3072x4098  *
";
}
