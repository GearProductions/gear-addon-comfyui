//! How a clip goes to the server: the passes it is cut into (`frames.mode` of the manifest),
//! the 8n + 1 frame count the model takes, the size padding and the fit into the model's
//! working size.

use super::manifest::{Fit, FrameMode, Frames};

/// One server pass over a run of clip frames.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pass {
    /// First clip frame (index in the range, from 0) and how many the pass takes.
    pub start: usize,
    pub len: usize,
    /// Frames sent: `len` padded to 8n + 1 (the last frame repeated).
    pub model_len: usize,
    /// Prefix mode: frames of the previous pass's output given through the "prefix" input
    /// (the first ones of this pass's run); 0 for the first pass and the other modes.
    pub prefix: usize,
    /// First clip frame whose output this pass delivers (prefix mode: after the previous pass's
    /// frames; overlap mode: its start, cross-faded over the overlap).
    pub fresh_from: usize,
}

impl Pass {
    pub fn end(&self) -> usize {
        self.start + self.len
    }

    /// Clip frames of the pass, in order.
    pub fn frames(&self) -> std::ops::Range<usize> {
        self.start..self.end()
    }
}

/// Frame count the model accepts (8n + 1), at least `n`.
pub fn model_len(n: usize) -> usize {
    if n <= 1 {
        1
    } else {
        (n - 1).div_ceil(8) * 8 + 1
    }
}

/// The passes over `n` clip frames.
pub fn passes(n: usize, f: &Frames) -> Vec<Pass> {
    let n = n.max(1);
    let chunk = f.chunk as usize;
    if f.mode == FrameMode::Server || chunk == 0 || n <= chunk {
        return vec![Pass {
            start: 0,
            len: n,
            model_len: model_len(n),
            prefix: 0,
            fresh_from: 0,
        }];
    }
    let (step, prefix) = match f.mode {
        FrameMode::Overlap => (chunk - (f.overlap as usize).min(chunk - 1), 0),
        FrameMode::Prefix => (chunk - (f.prefix as usize).min(chunk - 1), f.prefix as usize),
        FrameMode::Server => unreachable!(),
    };
    let mut v: Vec<Pass> = Vec::new();
    let mut s = 0;
    loop {
        let last = s + chunk >= n;
        let start = if last { n - chunk } else { s };
        let prev_end = v.last().map(Pass::end).unwrap_or(0);
        let first = v.is_empty();
        let fresh_from = match f.mode {
            FrameMode::Prefix => prev_end,
            _ => start,
        };
        v.push(Pass {
            start,
            len: chunk,
            model_len: model_len(chunk),
            prefix: if first { 0 } else { prefix },
            fresh_from,
        });
        if last {
            break;
        }
        s += step;
    }
    v
}

/// Frames of A given as the "prefix" input on a run's first pass (which has no pass before it):
/// the manifest's prefix count, never more than the pass holds.
pub fn stand_in_count(pass: &Pass, prefix: u32) -> usize {
    (prefix as usize).min(pass.len).max(1)
}

/// Width and height rounded up to multiples of `multiple`.
pub fn padded_size(w: u32, h: u32, multiple: u32) -> (u32, u32) {
    let m = multiple.max(1);
    (w.div_ceil(m) * m, h.div_ceil(m) * m)
}

/// Size the plate is sent at under the manifest's `fit`: as it is, scaled down into the model's
/// working size (keeping the ratio), or refused when larger.
pub fn fitted_size(w: u32, h: u32, f: &Frames) -> Result<(u32, u32), String> {
    let (mw, mh) = (f.max_width.max(1), f.max_height.max(1));
    match f.fit {
        Fit::None => Ok((w, h)),
        Fit::Error if w > mw || h > mh => Err(format!(
            "The plate is {w} × {h}; this workflow takes at most {mw} × {mh} (frames.fit = \"error\")"
        )),
        Fit::Error => Ok((w, h)),
        Fit::Scale if w <= mw && h <= mh => Ok((w, h)),
        Fit::Scale => {
            let s = (mw as f64 / w as f64).min(mh as f64 / h as f64);
            Ok((
                ((w as f64 * s).round() as u32).clamp(2, mw) / 2 * 2,
                ((h as f64 * s).round() as u32).clamp(2, mh) / 2 * 2,
            ))
        }
    }
}

/// What becomes of a frame the server returned at `returned`, for a plate of `plate` sent
/// fitted to `fitted` and padded to `padded`: the part that holds the picture (its top left) and
/// the size of the result's frames.
/// - The padded size, or one between the fitted and the padded size (a graph that removed
///   padding itself): the fitted part, brought back to the plate's size.
/// - Any other size: the graph resized the picture (a canvas of its own, an enlargement). The
///   padding goes in the same proportion, and the result keeps the server's size along the
///   plate's long side, in the plate's proportions: a canvas rounded to a size multiple
///   stretches the picture by a few pixels, which a result laid back over its plate must not keep.
pub fn result_geometry(plate: (u32, u32), fitted: (u32, u32), padded: (u32, u32), returned: (u32, u32)) -> ((u32, u32), (u32, u32)) {
    let ((w, h), (fw, fh), (pw, ph), (rw, rh)) = (plate, fitted, padded, returned);
    if (fw..=pw).contains(&rw) && (fh..=ph).contains(&rh) {
        return (fitted, plate);
    }
    let part = |f: u32, p: u32, r: u32| ((f as f64 * r as f64 / p.max(1) as f64).round() as u32).clamp(1, r.max(1));
    let (kw, kh) = (part(fw, pw, rw), part(fh, ph, rh));
    let other = |long: u32, a: u32, b: u32| ((long as f64 * a as f64 / b.max(1) as f64).round() as u32).max(1);
    let out = if w >= h { (kw, other(kw, h, w)) } else { (other(kh, w, h), kh) };
    ((kw, kh), out)
}

/// Weight of the newer pass for clip frame `idx` inside an overlap starting at `ov_start` and
/// `ov_len` frames long: a linear cross-fade through the overlap.
pub fn fade_weight(idx: usize, ov_start: usize, ov_len: usize) -> f32 {
    if ov_len == 0 {
        return 1.0;
    }
    (((idx - ov_start) as f32 + 0.5) / ov_len as f32).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(mode: FrameMode, chunk: u32, overlap: u32, prefix: u32) -> Frames {
        Frames {
            mode,
            chunk,
            overlap,
            prefix,
            ..Frames::default()
        }
    }

    #[test]
    fn model_lengths() {
        assert_eq!(model_len(0), 1);
        assert_eq!(model_len(1), 1);
        assert_eq!(model_len(9), 9);
        assert_eq!(model_len(10), 17);
        assert_eq!(model_len(97), 97);
        assert_eq!(model_len(98), 105);
        assert_eq!(padded_size(1920, 1080, 32), (1920, 1088));
        assert_eq!(padded_size(64, 48, 32), (64, 64));
        assert_eq!(padded_size(64, 64, 1), (64, 64));
    }

    #[test]
    fn server_mode_is_one_pass() {
        let p = passes(10, &frames(FrameMode::Server, 97, 8, 17));
        assert_eq!(
            p,
            vec![Pass {
                start: 0,
                len: 10,
                model_len: 17,
                prefix: 0,
                fresh_from: 0
            }]
        );
        // chunk 0: the whole clip whatever the mode
        assert_eq!(passes(300, &frames(FrameMode::Overlap, 0, 8, 17)).len(), 1);
        // a clip shorter than the chunk: one pass of its own length
        assert_eq!(
            passes(40, &frames(FrameMode::Overlap, 49, 8, 17)),
            vec![Pass {
                start: 0,
                len: 40,
                model_len: 41,
                prefix: 0,
                fresh_from: 0
            }]
        );
    }

    #[test]
    fn overlap_passes_cover_and_overlap() {
        let f = frames(FrameMode::Overlap, 49, 8, 17);
        let p = passes(60, &f);
        assert_eq!(p.iter().map(|x| (x.start, x.len)).collect::<Vec<_>>(), [(0, 49), (11, 49)]);
        assert!(p.iter().all(|x| x.prefix == 0 && x.fresh_from == x.start && x.model_len == 49));
        let p = passes(256, &f);
        assert_eq!(p[0].start, 0);
        assert_eq!(p.last().unwrap().end(), 256);
        for w in p.windows(2) {
            assert!(w[1].start < w[0].end(), "passes overlap");
            assert!(w[0].end() - w[1].start >= 8, "by at least the overlap");
        }
        assert_eq!(fade_weight(11, 11, 8), 0.5 / 8.0);
        assert_eq!(fade_weight(18, 11, 8), 7.5 / 8.0);
        assert_eq!(fade_weight(3, 0, 0), 1.0);
    }

    #[test]
    fn stand_in_never_exceeds_the_pass() {
        let short = Pass {
            start: 0,
            len: 9,
            model_len: 9,
            prefix: 0,
            fresh_from: 0,
        };
        assert_eq!(stand_in_count(&short, 17), 9, "a clip shorter than the prefix");
        assert_eq!(
            stand_in_count(
                &Pass {
                    len: 97,
                    model_len: 97,
                    ..short.clone()
                },
                17
            ),
            17
        );
        assert_eq!(
            stand_in_count(
                &Pass {
                    len: 1,
                    model_len: 1,
                    ..short.clone()
                },
                0
            ),
            1
        );
    }

    #[test]
    fn prefix_passes_chain() {
        let f = frames(FrameMode::Prefix, 33, 8, 9);
        let p = passes(100, &f);
        assert_eq!(
            p.iter().map(|x| (x.start, x.len, x.prefix, x.fresh_from)).collect::<Vec<_>>(),
            [(0, 33, 0, 0), (24, 33, 9, 33), (48, 33, 9, 57), (67, 33, 9, 81)]
        );
        assert_eq!(p.last().unwrap().end(), 100);
        // every clip frame is delivered by exactly one pass
        let mut owner = vec![0usize; 100];
        for x in &p {
            for count in &mut owner[x.fresh_from..x.end()] {
                *count += 1;
            }
        }
        assert!(owner.iter().all(|&c| c == 1), "{owner:?}");
    }

    #[test]
    fn fit_modes() {
        let mut f = Frames::default();
        assert_eq!(fitted_size(4096, 2160, &f), Ok((4096, 2160)));
        f.fit = Fit::Error;
        assert!(fitted_size(4096, 2160, &f).unwrap_err().contains("4096 × 2160"));
        assert_eq!(fitted_size(1280, 720, &f), Ok((1280, 720)));
        f.fit = Fit::Scale;
        assert_eq!(fitted_size(1280, 720, &f), Ok((1280, 720)));
        assert_eq!(fitted_size(3840, 2160, &f), Ok((1920, 1080)));
        assert_eq!(fitted_size(2160, 3840, &f), Ok((612, 1088)));
    }

    #[test]
    fn a_returned_frame_gives_its_part_and_the_results_size() {
        // as sent: the padding cropped, the plate's size (a fitted plate is scaled back)
        assert_eq!(
            result_geometry((1920, 1080), (1920, 1080), (1920, 1088), (1920, 1088)),
            ((1920, 1080), (1920, 1080))
        );
        assert_eq!(
            result_geometry((3840, 2160), (1920, 1080), (1920, 1088), (1920, 1088)),
            ((1920, 1080), (3840, 2160))
        );
        // a graph that removed the padding itself
        assert_eq!(
            result_geometry((1920, 1080), (1920, 1080), (1920, 1088), (1920, 1080)),
            ((1920, 1080), (1920, 1080))
        );
        // enlarged twice: the result is twice the plate
        assert_eq!(
            result_geometry((1920, 1080), (1920, 1080), (1920, 1088), (3840, 2176)),
            ((3840, 2160), (3840, 2160))
        );
        // a small plate on a canvas rounded to 32: the server's width, the plate's proportions
        assert_eq!(
            result_geometry((896, 512), (896, 512), (896, 512), (1920, 1088)),
            ((1920, 1088), (1920, 1097))
        );
        // a result smaller than the plate (a 4K plate asked at FullHD)
        assert_eq!(
            result_geometry((3840, 2160), (3840, 2160), (3840, 2176), (1920, 1088)),
            ((1920, 1080), (1920, 1080))
        );
        // upright: the server's height
        assert_eq!(
            result_geometry((512, 896), (512, 896), (512, 896), (1088, 1920)),
            ((1088, 1920), (1097, 1920))
        );
        // never an empty part
        assert_eq!(result_geometry((64, 48), (64, 48), (64, 64), (1, 1)), ((1, 1), (1, 1)));
    }
}
