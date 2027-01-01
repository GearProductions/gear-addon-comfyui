//! Whole-shot alpha, refined in overlapping tiles at soft edges.
use crate::{
    shot::{self, Shot},
    workflow::{
        encode::{model_matte, Img},
        pass,
        plan::Pass,
    },
};
use gear_addon_live::program::{Fault, Job, Kind, Stage, Task};
use half::{f16, slice::HalfFloatSliceExt};
use rayon::prelude::*;
use serde_json::{json, Value};

/// Largest image the model takes in one go (multiples of 32).
const TW: usize = 1920;
const TH: usize = 1088;
/// Tile overlap (pixels).
const OV: usize = 320;

pub fn graph() -> Value {
    ltx_graph("", 32, 32, 1, 24., "")
}
pub fn task() -> Task {
    shot::task("matte", "Matte", graph(), Kind::Mask)
        .input(shot::port(Kind::Mask, "guide", "Object guide").optional())
        .about("Make a matte for a shot. An optional guide dims the surroundings of one object.")
}
#[derive(Default)]
struct Guide {
    mattes: std::collections::BTreeMap<i32, (usize, usize, Vec<bool>)>,
}
impl Guide {
    /// The object's surroundings at frame `f` at (w, h), 0..1: its matte grown by 1/70 of the
    /// long side, then blurred as much (the matte of the nearest frame where `f` has none).
    fn around(&self, f: i32, w: usize, h: usize) -> Option<Vec<f32>> {
        let (_, (mw, mh, m)) = self.mattes.iter().min_by_key(|(k, _)| (**k - f).abs())?;
        let (mw, mh) = (*mw, *mh);
        let r = (mw.max(mh) as f32 / 70.0).max(2.0);
        let outside: Vec<bool> = m.par_iter().map(|v| !v).collect();
        let away = inside_distance(&outside, mw, mh);
        let grown: Vec<f32> = away.par_iter().map(|d| (*d <= r) as u32 as f32).collect();
        let g = blur(&grown, mw, mh, r);
        Some(if (mw, mh) == (w, h) { g } else { resample(&g, mw, mh, 1, w, h) })
    }
}

/// Dims the frame away from the object (`g`: its surroundings): towards a dark grey of the
/// frame's mean colour.
fn dim(im: &mut [f32], g: &[f32]) {
    let n = (im.len() / 3) as f64;
    let mut mean = [0f64; 3];
    for p in im.as_chunks::<3>().0 {
        for k in 0..3 {
            mean[k] += p[k] as f64;
        }
    }
    let grey = mean.map(|v| (v / n * 0.6) as f32);
    im.par_chunks_exact_mut(3).zip(g.par_iter()).for_each(|(p, g)| {
        for k in 0..3 {
            p[k] = p[k] * g + grey[k] * (1.0 - g);
        }
    });
}

pub fn run(job: &Job) -> Result<(), Fault> {
    let shot = Shot::new(job, graph())?;
    let (w, h) = (shot.w, shot.h);
    let mut guide = Guide::default();
    if let Ok(media) = job.input("guide") {
        for (i, (_, path)) in media.paths().enumerate() {
            job.go()?;
            let (mw, mh, m) = shot::mask(&path)?;
            guide.mattes.insert(i as i32, (mw, mh, m.iter().map(|v| *v > 0.5).collect()));
        }
    }
    let run = Run { shot: &shot, guide: &guide };
    shot.run(
        |i, p| run.part(i, p),
        |data, prev, t| {
            data.par_iter_mut()
                .zip(prev)
                .for_each(|(a, b)| *a = (b as f32 * (1. - t) + *a as f32 * t + 0.5) as u16)
        },
        |idx, m| {
            let mut v: Vec<_> = m.iter().map(|a| *a as f32 / 65535.).collect();
            if let Some(g) = guide.around(idx as i32, w, h) {
                for (a, s) in v.iter_mut().zip(g) {
                    *a *= (s * 2.).min(1.)
                }
                let (mw, mh, inside) = &guide.mattes[&(idx as i32)];
                let object = inside.iter().filter(|v| **v).count() as f64 / (mw * mh) as f64;
                if v.iter().map(|a| *a as f64).sum::<f64>() / ((w * h) as f64) < 0.2 * object {
                    job.warn(format!(
                        "The model missed the guided object at frame {}",
                        job.input("clip")?.first.unwrap() + idx as i32
                    ));
                    v.fill(0.);
                }
            }
            Ok(Img::new(w as u32, h as u32, v.into_iter().flat_map(|x| [x; 4]).collect()))
        },
    )
}
struct Run<'a> {
    shot: &'a Shot<'a>,
    guide: &'a Guide,
}
impl Run<'_> {
    fn part(&self, pi: usize, p: &Pass) -> Result<Vec<Vec<u16>>, Fault> {
        let (start, len, n_model) = (p.start, p.len, p.model_len);
        let job = self.shot.job;
        let (w, h) = (self.shot.w, self.shot.h);
        // --- frames
        let mut imgs: Vec<Vec<f16>> = Vec::with_capacity(len);
        for k in 0..len {
            job.progress(Stage::Preparing, k, len, "Reading frames")?;
            let mut f = self.shot.frame(start + k)?;
            if let Some(g) = self.guide.around((start + k) as i32, w, h) {
                dim(&mut f, &g)
            }
            imgs.push(f.into_iter().map(f16::from_f32).collect());
        }
        let (s0, levels) = levels_for(w, h);
        // --- whole shot, fitted in 1920×1088 (padded to multiples of 32)
        let (w0, h0) = (((w as f64 * s0) as usize / 2 * 2).max(32), ((h as f64 * s0) as usize / 2 * 2).max(32));
        let scaled = |nw, nh| -> std::borrow::Cow<'_, [Vec<f16>]> {
            if (nw, nh) == (w, h) {
                return std::borrow::Cow::Borrowed(&imgs);
            }
            std::borrow::Cow::Owned(
                imgs.par_iter()
                    .map(|im| resample(&im.to_f32_vec(), w, h, 3, nw, nh).into_iter().map(f16::from_f32).collect())
                    .collect(),
            )
        };
        let mut prev = self.pass(&format!("p{pi}_L0"), &scaled(w0, h0), w0, h0, n_model, "Whole-shot pass")?;
        let (mut pw, mut ph) = (w0, h0);
        let core_src = prev.clone();
        // --- tile levels (memory: the previous level stays at its own size, enlarged per tile; the
        // sums are kept in half floats)
        for (li, &sc) in levels.iter().enumerate() {
            let (lw, lh) = (((w as f64 * sc).round() as usize).max(32), ((h as f64 * sc).round() as usize).max(32));
            let lev_imgs = scaled(lw, lh);
            // tiles where the previous level has an edge (soft values) in any frame, with margin
            let mut soft = vec![false; pw * ph];
            for g in &prev {
                soft.par_iter_mut().zip(g.par_iter()).for_each(|(s, v)| *s |= *v > 0.03 && *v < 0.97);
            }
            let (tw, th) = (TW.min(lw / 32 * 32), TH.min(lh / 32 * 32));
            let margin = 32usize;
            let (fx, fy) = (pw as f64 / lw as f64, ph as f64 / lh as f64);
            let tiles: Vec<(usize, usize)> = tile_starts(lh, th)
                .into_iter()
                .flat_map(|y| tile_starts(lw, tw).into_iter().map(move |x| (x, y)))
                .filter(|&(x, y)| {
                    let (x0, y0) = (
                        (x.saturating_sub(margin) as f64 * fx) as usize,
                        (y.saturating_sub(margin) as f64 * fy) as usize,
                    );
                    let x1 = (((x + tw + margin).min(lw) as f64 * fx).ceil() as usize).min(pw);
                    let y1 = (((y + th + margin).min(lh) as f64 * fy).ceil() as usize).min(ph);
                    (y0..y1).any(|yy| soft[yy * pw + x0..yy * pw + x1].iter().any(|&s| s))
                })
                .collect();
            let ramp = |n: usize| -> Vec<f32> { (0..n).map(|i| ((i + 1).min(n - i) as f32 / (OV as f32 / 2.0)).min(1.0)).collect() };
            let (rx, ry) = (ramp(tw), ramp(th));
            let mut acc = vec![vec![half::f16::ZERO; lw * lh]; len];
            let mut wsum = vec![vec![half::f16::ZERO; lw * lh]; len];
            for (k, &(x, y)) in tiles.iter().enumerate() {
                let label = format!("Level {}, tile {} of {}", li + 1, k + 1, tiles.len());
                job.progress(Stage::Sending, k, tiles.len(), label.clone())?;
                let crops: Vec<_> = lev_imgs.par_iter().map(|im| crop_rgb(im, lw, x, y, tw, th)).collect();
                let m = self.pass(&format!("p{pi}_L{}_{k:02}", li + 1), &crops, tw, th, n_model, &label)?;
                // the previous level over this tile
                let gt: Vec<Vec<f32>> = prev.par_iter().map(|g| upsample_crop(g, pw, ph, lw, lh, x, y, tw, th)).collect();
                // a tile that came out inverted (subject black) is turned back
                let (mut d_same, mut d_inv) = (0f64, 0f64);
                for (mf, gf) in m.iter().zip(&gt) {
                    for (a, b) in mf.iter().zip(gf).step_by(7) {
                        d_same += (a - b).abs() as f64;
                        d_inv += (1.0 - a - b).abs() as f64;
                    }
                }
                let flip = d_inv < d_same;
                // trust: where the tile agrees (low-pass) with the previous level, measured at 1/4
                let (qw, qh) = ((tw / 4).max(1), (th / 4).max(1));
                let sig = (6.0 / sc).max(4.0) as f32 / 4.0;
                acc.par_iter_mut()
                    .zip(wsum.par_iter_mut())
                    .zip(m.par_iter().zip(gt.par_iter()))
                    .for_each(|((ac, ws), (mf, gf))| {
                        let mf: Vec<f32> = if flip { mf.iter().map(|v| 1.0 - v).collect() } else { mf.clone() };
                        let mq = blur(&resample(&mf, tw, th, 1, qw, qh), qw, qh, sig);
                        let gq = blur(&resample(gf, tw, th, 1, qw, qh), qw, qh, sig);
                        let agree_q: Vec<f32> = mq
                            .iter()
                            .zip(&gq)
                            .map(|(a, b)| (-((a - b) * (a - b)) / (2.0 * 0.12 * 0.12)).exp())
                            .collect();
                        let agree = resample(&agree_q, qw, qh, 1, tw, th);
                        for yy in 0..th {
                            for xx in 0..tw {
                                let wt = rx[xx] * ry[yy] * agree[yy * tw + xx];
                                let o = (y + yy) * lw + x + xx;
                                ac[o] = half::f16::from_f32(ac[o].to_f32() + mf[yy * tw + xx] * wt);
                                ws[o] = half::f16::from_f32(ws[o].to_f32() + wt);
                            }
                        }
                    });
            }
            let old = std::mem::take(&mut prev);
            prev = acc
                .into_par_iter()
                .zip(wsum.into_par_iter())
                .zip(old.par_iter())
                .map(|((ac, ws), p)| {
                    let g = resample(p, pw, ph, 1, lw, lh);
                    ac.iter()
                        .zip(&ws)
                        .zip(&g)
                        .map(|((a, s), g)| {
                            let (a, s) = (a.to_f32(), s.to_f32());
                            let lev = if s > 0.05 { a / s.max(1e-6) } else { *g };
                            let trust = (s / 0.5).clamp(0.0, 1.0);
                            (lev * trust + g * (1.0 - trust)).clamp(0.0, 1.0)
                        })
                        .collect()
                })
                .collect();
            (pw, ph) = (lw, lh);
        }
        // the frames are no longer needed
        drop(imgs);
        // --- final: tile edges with clean black / white points, the whole-shot pass fills the core
        let k = w.max(h) as f32 / 4096.0;
        let (inner, ramp_w, reach) = (12.0 * k, 24.0 * k, 96.0 * k);
        let tiled = !levels.is_empty();
        // one frame at a time (each step is parallel inside): at 12K a frame's work images take
        // gigabytes; kept on 16 bits
        let to16 = |v: f32| (v.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16;
        let out: Vec<Vec<u16>> = prev
            .into_iter()
            .zip(core_src)
            .map(|(t, g0)| {
                let t = if (pw, ph) == (w, h) { t } else { resample(&t, pw, ph, 1, w, h) };
                if !tiled {
                    return t.par_iter().map(|v| to16(*v)).collect();
                }
                let g = resample(&g0, w0, h0, 1, w, h);
                let inside: Vec<bool> = g.par_iter().map(|v| *v > 0.95).collect();
                let d = inside_distance(&inside, w, h);
                drop(inside);
                // a tile cannot add anything far from what the whole-shot pass saw (veils of
                // empty tiles): beyond `reach` outside it, the matte fades to 0
                let outside: Vec<bool> = g.par_iter().map(|v| *v <= 0.02).collect();
                drop(g);
                let away = inside_distance(&outside, w, h);
                drop(outside);
                t.par_iter()
                    .zip(d.par_iter())
                    .zip(away.par_iter())
                    .map(|((tv, dv), av)| {
                        let gate = (1.0 - (av - reach) / reach).clamp(0.0, 1.0);
                        to16((((tv - 0.04) / 0.9).clamp(0.0, 1.0) * gate).max(((dv - inner) / ramp_w).clamp(0.0, 1.0)))
                    })
                    .collect()
            })
            .collect();
        Ok(out)
    }

    fn pass(&self, folder: &str, frames: &[Vec<f16>], w: usize, h: usize, n: usize, label: &str) -> Result<Vec<Vec<f32>>, Fault> {
        let (pw, ph) = (w.div_ceil(32) * 32, h.div_ceil(32) * 32);
        let dir = format!("{}/{folder}", self.shot.root.name);
        let mut uploads = pass::Uploads::new(self.shot.job, &self.shot.client);
        for k in 0..n {
            self.shot.job.progress(Stage::Sending, k, n, label.to_owned())?;
            let padded = pad_rgb(&frames[k.min(frames.len() - 1)], w, h, pw, ph);
            shot::send(&mut uploads, &dir, k, pw, ph, padded)?;
        }
        uploads.finish()?;
        let graph = ltx_graph(&dir, pw, ph, n, self.shot.fps, &format!("{dir}/matte"));
        let id = self.shot.submit(graph, &dir)?;
        let mut out = Vec::new();
        self.shot.collect(&id, label, "24", frames.len(), |_, img| {
            if (img.w as usize, img.h as usize) != (pw, ph) {
                return Err("The matte has the wrong size".into());
            }
            out.push(
                img.rgba
                    .chunks_exact(4 * pw)
                    .take(h)
                    .flat_map(|row| row.as_chunks::<4>().0.iter().take(w).map(model_matte))
                    .collect(),
            );
            Ok(())
        })?;
        Ok(out)
    }
}

/// Separable resampling of `c`-channel f32 images: area average when shrinking, linear when
/// enlarging.
pub(crate) fn resample(src: &[f32], w: usize, h: usize, c: usize, nw: usize, nh: usize) -> Vec<f32> {
    let wx = weights(w, nw);
    let wy = weights(h, nh);
    // rows
    let mut tmp = vec![0f32; nw * h * c];
    tmp.par_chunks_mut(nw * c).enumerate().for_each(|(y, row)| {
        let s = &src[y * w * c..(y + 1) * w * c];
        for (x, ws) in wx.iter().enumerate() {
            for k in 0..c {
                row[x * c + k] = ws.iter().map(|&(i, wt)| s[i * c + k] * wt).sum();
            }
        }
    });
    let mut out = vec![0f32; nw * nh * c];
    out.par_chunks_mut(nw * c).enumerate().for_each(|(y, row)| {
        for &(i, wt) in &wy[y] {
            let s = &tmp[i * nw * c..(i + 1) * nw * c];
            for (o, v) in row.iter_mut().zip(s) {
                *o += v * wt;
            }
        }
    });
    out
}

/// Contributions (source index, weight) of each destination sample.
fn weights(n: usize, nn: usize) -> Vec<Vec<(usize, f32)>> {
    let scale = n as f64 / nn as f64;
    (0..nn)
        .map(|j| {
            if scale > 1.0 {
                // area: the source span [j·s, (j+1)·s)
                let (a, b) = (j as f64 * scale, (j as f64 + 1.0) * scale);
                let mut v = Vec::new();
                let mut i = a.floor() as usize;
                while (i as f64) < b && i < n {
                    let cov = (b.min(i as f64 + 1.0) - a.max(i as f64)).max(0.0);
                    if cov > 0.0 {
                        v.push((i, (cov / scale) as f32));
                    }
                    i += 1;
                }
                v
            } else {
                let x = ((j as f64 + 0.5) * scale - 0.5).max(0.0);
                let i = (x.floor() as usize).min(n - 1);
                let t = (x - i as f64) as f32;
                if i + 1 < n {
                    vec![(i, 1.0 - t), (i + 1, t)]
                } else {
                    vec![(i, 1.0)]
                }
            }
        })
        .collect()
}

/// Gaussian blur of a one-channel image (separable, kernel to 3 σ).
fn blur(img: &[f32], w: usize, h: usize, sigma: f32) -> Vec<f32> {
    let r = (sigma * 3.0).ceil() as isize;
    let k: Vec<f32> = (-r..=r).map(|i| (-(i * i) as f32 / (2.0 * sigma * sigma)).exp()).collect();
    let sum: f32 = k.iter().sum();
    // Divide after summing so a solid guide stays exactly one.
    let mut tmp = vec![0f32; w * h];
    tmp.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (x, o) in row.iter_mut().enumerate() {
            *o = k
                .iter()
                .enumerate()
                .map(|(j, kv)| img[y * w + (x as isize + j as isize - r).clamp(0, w as isize - 1) as usize] * kv)
                .sum::<f32>()
                / sum;
        }
    });
    let mut out = vec![0f32; w * h];
    out.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (x, o) in row.iter_mut().enumerate() {
            *o = k
                .iter()
                .enumerate()
                .map(|(j, kv)| tmp[(y as isize + j as isize - r).clamp(0, h as isize - 1) as usize * w + x] * kv)
                .sum::<f32>()
                / sum;
        }
    });
    out
}

/// Distance (pixels) from each inside pixel to the nearest outside one; 0 outside (exact
/// Euclidean distance transform, two passes of lower envelopes of parabolas).
pub(crate) fn inside_distance(inside: &[bool], w: usize, h: usize) -> Vec<f32> {
    const INF: f32 = 1e20;
    let mut g = vec![0f32; w * h];
    // columns
    let cols: Vec<Vec<f32>> = (0..w)
        .into_par_iter()
        .map(|x| {
            let f: Vec<f32> = (0..h).map(|y| if inside[y * w + x] { INF } else { 0.0 }).collect();
            edt_1d(&f)
        })
        .collect();
    for (x, c) in cols.iter().enumerate() {
        for y in 0..h {
            g[y * w + x] = c[y];
        }
    }
    g.par_chunks_mut(w).for_each(|row| {
        let d = edt_1d(row);
        for (o, v) in row.iter_mut().zip(d) {
            *o = v.sqrt();
        }
    });
    g
}

/// Squared distance transform of a sampled function (Felzenszwalb & Huttenlocher).
fn edt_1d(f: &[f32]) -> Vec<f32> {
    let n = f.len();
    let mut d = vec![0f32; n];
    let mut v = vec![0usize; n];
    let mut z = vec![0f32; n + 1];
    let mut k = 0usize;
    z[0] = f32::NEG_INFINITY;
    z[1] = f32::INFINITY;
    for q in 1..n {
        loop {
            let p = v[k];
            let s = ((f[q] + (q * q) as f32) - (f[p] + (p * p) as f32)) / (2.0 * q as f32 - 2.0 * p as f32);
            if s <= z[k] && k > 0 {
                k -= 1;
                continue;
            }
            if s <= z[k] {
                // k == 0: replace the first parabola
                v[0] = q;
                z[0] = f32::NEG_INFINITY;
                z[1] = f32::INFINITY;
                break;
            }
            k += 1;
            v[k] = q;
            z[k] = s;
            z[k + 1] = f32::INFINITY;
            break;
        }
    }
    k = 0;
    for (q, o) in d.iter_mut().enumerate() {
        while z[k + 1] < q as f32 {
            k += 1;
        }
        let p = v[k];
        let dq = q as f32 - p as f32;
        *o = dq * dq + f[p];
    }
    d
}

/// Tile origins along one axis: steps of (tile − overlap), the last one against the end.
pub(crate) fn tile_starts(n: usize, t: usize) -> Vec<usize> {
    if n <= t {
        return vec![0];
    }
    let mut v: Vec<usize> = (0..=n - t).step_by(t - OV.min(t / 2)).collect();
    if *v.last().unwrap() != n - t {
        v.push(n - t);
    }
    v
}

fn ltx_graph(folder: &str, w: usize, h: usize, n: usize, fps: f64, prefix: &str) -> Value {
    json!({
        "1": {"class_type": "UNETLoader", "inputs": {"unet_name": "ltx-2.5-22b-distilled-transformer-comfy-int8-convrot.safetensors", "weight_dtype": "default"}},
        "2": {"class_type": "LTXICLoRALoaderModelOnly", "inputs": {"model": ["1", 0], "lora_name": "ltx-2.5-22b-ic-lora-alpha-gen-0.9.safetensors", "strength_model": 1.0}},
        "3": {"class_type": "CLIPLoader", "inputs": {"clip_name": "gemma4-12b-with-proj-ltx-2.5-comfy-int8-convrot.safetensors", "type": "ltxv", "device": "default"}},
        "4": {"class_type": "CLIPTextEncode", "inputs": {"text": "", "clip": ["3", 0]}},
        "5": {"class_type": "CLIPTextEncode", "inputs": {"text": "", "clip": ["3", 0]}},
        "6": {"class_type": "LTXVConditioning", "inputs": {"positive": ["4", 0], "negative": ["5", 0], "frame_rate": fps}},
        "7": {"class_type": "VAELoader", "inputs": {"vae_name": shot::VIDEO_VAE}},
        "8": {"class_type": "VAELoader", "inputs": {"vae_name": "ltx-2.5-audio-vae-bf16.safetensors"}},
        "9": shot::loader(folder, fps),
        "10": {"class_type": "EmptyLTXVLatentVideo", "inputs": {"width": w, "height": h, "length": n, "batch_size": 1}},
        "11": {"class_type": "LTXAddVideoICLoRAGuide", "inputs": {"positive": ["6", 0], "negative": ["6", 1], "vae": ["7", 0], "latent": ["10", 0], "image": ["9", 0],
            "frame_idx": 0, "strength": 1.0, "latent_downscale_factor": ["2", 1], "crop": "disabled", "use_tiled_encode": true, "tile_size": 512, "tile_overlap": 64}},
        "12": {"class_type": "EmptyAudio", "inputs": {"duration": (n as f64 / fps).max(1.0), "sample_rate": 44100, "channels": 2}},
        "13": {"class_type": "VAEEncodeAudio", "inputs": {"audio": ["12", 0], "vae": ["8", 0]}},
        "14": {"class_type": "LTXVSetAudioRefTokens", "inputs": {"positive": ["6", 0], "negative": ["6", 1], "audio_latent": ["13", 0]}},
        "15": {"class_type": "LTXVConcatAVLatent", "inputs": {"video_latent": ["11", 2], "audio_latent": ["14", 2]}},
        "16": {"class_type": "RandomNoise", "inputs": {"noise_seed": 1234}},
        "17": {"class_type": "KSamplerSelect", "inputs": {"sampler_name": "euler_ancestral"}},
        "18": {"class_type": "ManualSigmas", "inputs": {"sigmas": "1.0, 0.99375, 0.9875, 0.98125, 0.975, 0.909375, 0.725, 0.421875, 0.0"}},
        "19": {"class_type": "CFGGuider", "inputs": {"model": ["2", 0], "positive": ["11", 0], "negative": ["11", 1], "cfg": 1.0}},
        "20": {"class_type": "SamplerCustomAdvanced", "inputs": {"noise": ["16", 0], "guider": ["19", 0], "sampler": ["17", 0], "sigmas": ["18", 0], "latent_image": ["15", 0]}},
        "21": {"class_type": "LTXVSeparateAVLatent", "inputs": {"av_latent": ["20", 0]}},
        "22": {"class_type": "LTXVCropGuides", "inputs": {"positive": ["11", 0], "negative": ["11", 1], "latent": ["21", 0]}},
        "23": {"class_type": "VAEDecodeTiled", "inputs": {"samples": ["22", 2], "vae": ["7", 0], "tile_size": 512, "overlap": 64, "temporal_size": 64, "temporal_overlap": 8}},
        "24": shot::saver(json!(["23",0]), prefix),
    })
}

/// Levels of the cascade for a (w, h) shot: the whole-shot scale, and the scales of the tile
/// passes (ascending, the last one 1; none when the shot fits the model at once).
fn levels_for(w: usize, h: usize) -> (f64, Vec<f64>) {
    let s0 = (TW as f64 / w as f64).min(TH as f64 / h as f64).min(1.0);
    let mut v = Vec::new();
    let mut sc = 1.0;
    while s0 < 1.0 && sc > s0 * 1.4 {
        v.push(sc);
        sc *= 0.5;
    }
    v.reverse();
    (s0, v)
}

/// Part (x, y, w, h) of `src` (sw × sh) resampled to (dw, dh): the same values as `resample`,
/// without making the whole image.
#[allow(clippy::too_many_arguments)]
pub(crate) fn upsample_crop(src: &[f32], sw: usize, sh: usize, dw: usize, dh: usize, x: usize, y: usize, w: usize, h: usize) -> Vec<f32> {
    let wx = weights(sw, dw);
    let wy = weights(sh, dh);
    let mut out = vec![0f32; w * h];
    out.par_chunks_mut(w).enumerate().for_each(|(yy, row)| {
        for (xx, o) in row.iter_mut().enumerate() {
            let mut v = 0.0;
            for &(j, b) in &wy[y + yy] {
                for &(i, a) in &wx[x + xx] {
                    v += src[j * sw + i] * a * b;
                }
            }
            *o = v;
        }
    });
    out
}

pub(crate) fn crop_rgb<T: Copy>(src: &[T], sw: usize, x: usize, y: usize, w: usize, h: usize) -> Vec<T> {
    (0..h)
        .flat_map(|yy| src[((y + yy) * sw + x) * 3..((y + yy) * sw + x + w) * 3].iter().copied())
        .collect()
}

/// Pads to (pw, ph) by repeating the last row / column.
fn pad_rgb(src: &[f16], w: usize, h: usize, pw: usize, ph: usize) -> Vec<f32> {
    if (pw, ph) == (w, h) {
        return src.to_f32_vec();
    }
    let mut out = Vec::with_capacity(pw * ph * 3);
    for y in 0..ph {
        for x in 0..pw {
            let i = (y.min(h - 1) * w + x.min(w - 1)) * 3;
            out.extend(src[i..i + 3].iter().map(|v| v.to_f32()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_overlap_and_cover() {
        use crate::workflow::plan::model_len;
        let parts = |n| shot::parts(n).iter().map(|p| (p.start, p.len)).collect::<Vec<_>>();
        assert_eq!(parts(1), vec![(0, 1)]);
        assert_eq!(parts(49), vec![(0, 49)]);
        assert_eq!(parts(60), vec![(0, 49), (11, 49)]);
        let p = parts(256);
        assert_eq!(p.first(), Some(&(0, 49)));
        assert_eq!(p.last().map(|x| x.0 + x.1), Some(256));
        for w in p.windows(2) {
            assert!(w[1].0 < w[0].0 + w[0].1, "parts overlap");
        }
        assert_eq!(model_len(1), 1);
        assert_eq!(model_len(9), 9);
        assert_eq!(model_len(10), 17);
    }

    #[test]
    fn tiles_cover_the_image() {
        assert_eq!(tile_starts(4096, 1920), vec![0, 1600, 2176]);
        assert_eq!(tile_starts(2160, 1088), vec![0, 768, 1072]);
        assert_eq!(tile_starts(33, 32), vec![0, 1]);
        assert_eq!(tile_starts(1000, 1920), vec![0]);
    }

    #[test]
    fn distance_inside() {
        // a 9×9 square inside a 13×13 image: centre 5 pixels from the outside ring
        let (w, h) = (13, 13);
        let inside: Vec<bool> = (0..w * h).map(|i| (2..11).contains(&(i % w)) && (2..11).contains(&(i / w))).collect();
        let d = inside_distance(&inside, w, h);
        assert!((d[6 * w + 6] - 5.0).abs() < 1e-4, "{}", d[6 * w + 6]);
        assert_eq!(d[0], 0.0);
        assert!((d[2 * w + 6] - 1.0).abs() < 1e-4);
    }

    #[test]
    fn resample_keeps_mean() {
        let (w, h) = (64, 32);
        let src: Vec<f32> = (0..w * h).map(|i| (i % w) as f32 / w as f32).collect();
        let small = resample(&src, w, h, 1, 16, 8);
        let mean = |v: &[f32]| v.iter().sum::<f32>() / v.len() as f32;
        assert!((mean(&src) - mean(&small)).abs() < 1e-3);
        let big = resample(&small, 16, 8, 1, 64, 32);
        assert!((mean(&big) - mean(&src)).abs() < 0.02);
    }

    #[test]
    fn crop_like_whole() {
        let (w, h) = (40, 30);
        let src: Vec<f32> = (0..w * h).map(|i| ((i * 37) % 101) as f32 / 100.0).collect();
        let whole = resample(&src, w, h, 1, 100, 75);
        let part = upsample_crop(&src, w, h, 100, 75, 20, 10, 30, 25);
        for yy in 0..25 {
            for xx in 0..30 {
                assert!((part[yy * 30 + xx] - whole[(10 + yy) * 100 + 20 + xx]).abs() < 1e-4);
            }
        }
    }

    /// A guide keeps the object and its surroundings, dims what is far, and takes the matte of
    /// the nearest frame where a frame has none.
    #[test]
    fn guide_keeps_the_object_surroundings() {
        let (w, h) = (140, 70);
        let square: Vec<bool> = (0..w * h).map(|i| (50..90).contains(&(i % w)) && (20..50).contains(&(i / w))).collect();
        let g = Guide {
            mattes: [(10, (w, h, square))].into_iter().collect(),
        };
        let a = g.around(12, w, h).expect("nearest frame");
        assert!(a[35 * w + 70] > 0.99, "inside {}", a[35 * w + 70]);
        assert!(a[35 * w + 91] > 0.5, "just outside {}", a[35 * w + 91]);
        assert!(a[35 * w + 5] < 0.01, "far {}", a[35 * w + 5]);
        let mut im = vec![200.; w * h * 3];
        dim(&mut im, &a);
        assert_eq!(im[(35 * w + 70) * 3], 200.);
        assert_eq!(im[(35 * w + 5) * 3], 120.);
    }

    #[test]
    fn levels_follow_the_size() {
        assert!(levels_for(1920, 1080).1.is_empty());
        assert_eq!(levels_for(4096, 2160).1, vec![1.0]);
        assert_eq!(levels_for(11648, 8736).1, vec![0.25, 0.5, 1.0]);
    }
}
