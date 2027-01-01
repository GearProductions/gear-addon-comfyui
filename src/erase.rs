//! Two-stage inpainting over one common crop for the shot.
use crate::{
    matte as am,
    shot::{self, Shot},
    workflow::{
        encode::{self, Img},
        manifest::Encoding,
        pass,
        plan::Pass,
    },
};
use gear_addon_live::{
    program::{Fault, Job, Kind, Stage, Task},
    SettingSpec,
};
use rayon::prelude::*;
use serde_json::{json, Value};

const MW: usize = 1792;
const MH: usize = 1024;

pub fn graph() -> Value {
    erase_graph("", 32, 32, 64, 64, 1, 24., "")
}
pub fn task() -> Task {
    shot::task("erase", "Erase", graph(), Kind::Clip)
        .input(shot::port(Kind::Mask, "mask", "Mask"))
        .setting(SettingSpec::number("grow", "Grow (pixels)", 0., 0., 4096.))
        .about("Fill a masked area and return a premultiplied patch to place over the clip.")
}

struct Run<'a> {
    shot: &'a Shot<'a>,
    masks: Vec<Vec<f32>>,
    mw: usize,
    mh: usize,
    grow: f32,
}

pub fn run(job: &Job) -> Result<(), Fault> {
    let shot = Shot::new(job, graph())?;
    let (w, h) = (shot.w, shot.h);
    let mut run = Run {
        shot: &shot,
        masks: vec![],
        mw: 0,
        mh: 0,
        grow: job.number("grow") as f32,
    };
    let mask = job.input("mask")?;
    if mask.count() > 400 {
        return Err("Select at most 400 frames for erase".into());
    }
    for (i, (_, path)) in mask.paths().enumerate() {
        job.progress(Stage::Preparing, i, mask.count(), "Finding the mask bounds")?;
        let (mw, mh, m) = shot::mask(&path)?;
        if i > 0 && (mw, mh) != (run.mw, run.mh) {
            return Err("The mask changes size".into());
        }
        run.mw = mw;
        run.mh = mh;
        run.masks.push(m)
    }
    let b = mask_box(&run.masks, run.mw, run.mh, w, h).ok_or("The mask is empty on these frames")?;
    let (crop, model) = plan(w, h, b, run.grow as f64);
    let [cx, cy, cw, _] = crop;
    shot.run(
        |i, p| run.part(i, p, crop, model),
        |data, prev, t| data.par_iter_mut().zip(prev).for_each(|(a, b)| *a = b * (1. - t) + *a * t),
        |_, data| {
            let mut frame = vec![0.; w * h * 4];
            for (y, row) in data.chunks_exact(4 * cw).enumerate() {
                let at = ((cy + y) * w + cx) * 4;
                frame[at..at + row.len()].copy_from_slice(row);
            }
            Ok(Img::new(w as u32, h as u32, frame))
        },
    )
}
fn mask_box(masks: &[Vec<f32>], mw: usize, mh: usize, w: usize, h: usize) -> Option<[f64; 4]> {
    let mut b = [usize::MAX, usize::MAX, 0, 0];
    for m in masks {
        for y in 0..mh {
            let row = &m[y * mw..(y + 1) * mw];
            if let (Some(x0), Some(x1)) = (row.iter().position(|v| *v > 0.02), row.iter().rposition(|v| *v > 0.02)) {
                b = [b[0].min(x0), b[1].min(y), b[2].max(x1 + 1), b[3].max(y + 1)];
            }
        }
    }
    if b[0] == usize::MAX {
        return None;
    }
    let (fx, fy) = (w as f64 / mw as f64, h as f64 / mh as f64);
    Some([b[0] as f64 * fx, b[1] as f64 * fy, b[2] as f64 * fx, b[3] as f64 * fy])
}

/// The crop (x, y, w, h) around the box, with context around it, at the model's proportions,
/// and the model size of stage 2. A crop that would not fit becomes the whole frame (shorter
/// side 1024 for the model, multiples of 64).
fn plan(w: usize, h: usize, b: [f64; 4], grow: f64) -> ([usize; 4], (usize, usize)) {
    let (mw, mh) = if w >= h { (MW, MH) } else { (MH, MW) };
    let ar = mw as f64 / mh as f64;
    let (bw, bh) = (b[2] - b[0] + 2.0 * grow, b[3] - b[1] + 2.0 * grow);
    let (mut cw, mut ch) = ((bw * 1.6).max(mw as f64), (bh * 1.6).max(mh as f64));
    if cw / ch > ar {
        ch = cw / ar;
    } else {
        cw = ch * ar;
    }
    if cw >= w as f64 || ch >= h as f64 {
        let s = 1024.0 / w.min(h) as f64;
        let r = |v: usize| (((v as f64 * s) / 64.0).round() as usize).max(1) * 64;
        return ([0, 0, w, h], (r(w), r(h)));
    }
    let (cw, ch) = (cw.round() as usize, ch.round() as usize);
    let (cx, cy) = ((b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0);
    let x = (cx - cw as f64 / 2.0).round().clamp(0.0, (w - cw) as f64) as usize;
    let y = (cy - ch as f64 / 2.0).round().clamp(0.0, (h - ch) as f64) as usize;
    ([x, y, cw, ch], (mw, mh))
}

#[allow(clippy::too_many_arguments)]
fn erase_graph(dir: &str, w1: usize, h1: usize, w2: usize, h2: usize, n: usize, fps: f64, prefix: &str) -> Value {
    let l = |id: u32, o: u32| json!([id.to_string(), o]);
    let load = |sub: &str| shot::loader(&format!("{dir}/{sub}"), fps);
    // two halves: one literal this size exceeds the macro's recursion limit
    let mut g = json!({
        "1": {"class_type": "UNETLoader", "inputs": {"unet_name": "ltx-2.5-22b-distilled-transformer-comfy-int8-convrot.safetensors", "weight_dtype": "default"}},
        "2": {"class_type": "LTXICLoRALoaderModelOnly", "inputs": {"model": l(1, 0), "lora_name": "ltx-2.3-22b-ic-lora-in-outpainting-0.9.safetensors", "strength_model": 1.0}},
        "3": {"class_type": "CLIPLoader", "inputs": {"clip_name": "gemma4-12b-with-proj-ltx-2.5-comfy-int8-convrot.safetensors", "type": "ltxv", "device": "default"}},
        "4": {"class_type": "CLIPTextEncode", "inputs": {"text": "", "clip": l(3, 0)}},
        "5": {"class_type": "CLIPTextEncode", "inputs": {"text": "pc game, console game, video game, cartoon, childish, ugly", "clip": l(3, 0)}},
        "6": {"class_type": "LTXVConditioning", "inputs": {"positive": l(4, 0), "negative": l(5, 0), "frame_rate": fps}},
        "7": {"class_type": "VAELoader", "inputs": {"vae_name": shot::VIDEO_VAE}},
        "8": {"class_type": "VAELoader", "inputs": {"vae_name": "ltx-2.5-audio-vae-bf16.safetensors"}},
        // stage 1: half size
        "9": load("s1"),
        "10": load("m1"),
        "11": {"class_type": "ImageToMask", "inputs": {"image": l(10, 0), "channel": "red"}},
        "12": {"class_type": "LTXVDilateVideoMask", "inputs": {"mask": l(11, 0), "spatial_radius": 15, "temporal_radius": 0}},
        "13": {"class_type": "LTXVInpaintPreprocess", "inputs": {"images": l(9, 0), "mask": l(12, 0)}},
        "14": {"class_type": "EmptyLTXVLatentVideo", "inputs": {"width": w1, "height": h1, "length": n, "batch_size": 1}},
        "15": {"class_type": "LTXAddVideoICLoRAGuideAdvanced", "inputs": {"positive": l(6, 0), "negative": l(6, 1), "vae": l(7, 0), "latent": l(14, 0), "image": l(13, 0), "frame_idx": 0, "strength": 1.0,
            "latent_downscale_factor": 1.0, "crop": "disabled", "use_tiled_encode": false, "tile_size": 256, "tile_overlap": 64, "attention_strength": 1.0}},
        "16": {"class_type": "EmptyAudio", "inputs": {"duration": (n as f64 / fps).max(1.0), "sample_rate": 44100, "channels": 2}},
        "17": {"class_type": "VAEEncodeAudio", "inputs": {"audio": l(16, 0), "vae": l(8, 0)}},
        "18": {"class_type": "LTXVSetAudioRefTokens", "inputs": {"positive": l(15, 0), "negative": l(15, 1), "audio_latent": l(17, 0)}},
        "19": {"class_type": "LTXVConcatAVLatent", "inputs": {"video_latent": l(15, 2), "audio_latent": l(18, 2)}},
        "20": {"class_type": "RandomNoise", "inputs": {"noise_seed": 43}},
        "21": {"class_type": "KSamplerSelect", "inputs": {"sampler_name": "euler_ancestral"}},
        "22": {"class_type": "ManualSigmas", "inputs": {"sigmas": "1.0, 0.99375, 0.9875, 0.98125, 0.975, 0.909375, 0.725, 0.421875, 0.0"}},
        "23": {"class_type": "CFGGuider", "inputs": {"model": l(2, 0), "positive": l(15, 0), "negative": l(15, 1), "cfg": 1.0}},
        "24": {"class_type": "SamplerCustomAdvanced", "inputs": {"noise": l(20, 0), "guider": l(23, 0), "sampler": l(21, 0), "sigmas": l(22, 0), "latent_image": l(19, 0)}},
        "25": {"class_type": "LTXVSeparateAVLatent", "inputs": {"av_latent": l(24, 1)}},
        "26": {"class_type": "LTXVCropGuides", "inputs": {"positive": l(15, 0), "negative": l(15, 1), "latent": l(25, 0)}},
        "27": {"class_type": "VAEDecodeTiled", "inputs": {"samples": l(26, 2), "vae": l(7, 0), "tile_size": 512, "overlap": 64, "temporal_size": 512, "temporal_overlap": 64}},
        "28": {"class_type": "LTXVLaplacianPyramidBlend", "inputs": {"image_a": l(27, 0), "image_b": l(13, 0), "mask": l(12, 0), "trim_to_shortest": true, "mask_low_res_dilation": 5}},
    });
    // stage 2: full size, refined
    let stage2 = json!({
        "29": load("s2"),
        "30": load("m2"),
        "31": {"class_type": "ImageToMask", "inputs": {"image": l(30, 0), "channel": "red"}},
        "32": {"class_type": "LTXVDilateVideoMask", "inputs": {"mask": l(31, 0), "spatial_radius": 30, "temporal_radius": 0}},
        "33": {"class_type": "LTXVInpaintPreprocess", "inputs": {"images": l(29, 0), "mask": l(32, 0)}},
        "34": {"class_type": "ImageScale", "inputs": {"image": l(28, 0), "upscale_method": "lanczos", "width": w2, "height": h2, "crop": "disabled"}},
        "35": {"class_type": "VAEEncodeTiled", "inputs": {"pixels": l(34, 0), "vae": l(7, 0), "tile_size": 512, "overlap": 64, "temporal_size": 500, "temporal_overlap": 64}},
        "36": {"class_type": "CFGGuider", "inputs": {"model": l(2, 0), "positive": l(26, 0), "negative": l(26, 1), "cfg": 1.0}},
        "37": {"class_type": "LTXVSetAudioRefTokens", "inputs": {"positive": l(26, 0), "negative": l(26, 1), "audio_latent": l(25, 1)}},
        "38": {"class_type": "LTXVConcatAVLatent", "inputs": {"video_latent": l(35, 0), "audio_latent": l(37, 2)}},
        "39": {"class_type": "RandomNoise", "inputs": {"noise_seed": 42}},
        "40": {"class_type": "KSamplerSelect", "inputs": {"sampler_name": "euler"}},
        "41": {"class_type": "ManualSigmas", "inputs": {"sigmas": "0.7250, 0.4219, 0.0"}},
        "42": {"class_type": "SamplerCustomAdvanced", "inputs": {"noise": l(39, 0), "guider": l(36, 0), "sampler": l(40, 0), "sigmas": l(41, 0), "latent_image": l(38, 0)}},
        "43": {"class_type": "LTXVSeparateAVLatent", "inputs": {"av_latent": l(42, 0)}},
        "44": {"class_type": "LTXVTiledVAEDecode", "inputs": {"vae": l(7, 0), "latents": l(43, 0), "horizontal_tiles": 2, "vertical_tiles": 2, "overlap": 6, "last_frame_fix": false}},
        "45": {"class_type": "LTXVLaplacianPyramidBlend", "inputs": {"image_a": l(44, 0), "image_b": l(33, 0), "mask": l(32, 0), "trim_to_shortest": true, "mask_low_res_dilation": 6}},
        "46": shot::saver(l(45, 0), prefix),
    });
    if let (Some(a), Value::Object(b)) = (g.as_object_mut(), stage2) {
        a.extend(b);
    }
    g
}

fn to_scene(rgb: &[f32]) -> Vec<f32> {
    let mut img = Img::new(
        (rgb.len() / 3) as u32,
        1,
        rgb.as_chunks::<3>().0.iter().flat_map(|p| [p[0], p[1], p[2], 1.]).collect(),
    );
    encode::decode(&mut img, Encoding::Srgb);
    img.rgba
}

impl Run<'_> {
    fn part(&self, pi: usize, p: &Pass, crop: [usize; 4], (w2, h2): (usize, usize)) -> Result<Vec<Vec<f32>>, Fault> {
        let (start, len, n_model) = (p.start, p.len, p.model_len);
        let (w, h, mw, mh) = (self.shot.w, self.shot.h, self.mw, self.mh);
        let dir = format!("{}/p{pi}", self.shot.root.name);
        let [cx, cy, cw, ch] = crop;
        let (w1, h1) = (w2 / 2, h2 / 2);

        // the crop's part of a mask, at (dw, dh)
        let mask_at = |m: &[f32], dw: usize, dh: usize| -> Vec<f32> {
            let (sx, sy) = (dw as f64 / cw as f64, dh as f64 / ch as f64);
            let (fw, fh) = (((w as f64 * sx).round() as usize).max(dw), ((h as f64 * sy).round() as usize).max(dh));
            let (x, y) = (
                ((cx as f64 * sx).round() as usize).min(fw - dw),
                ((cy as f64 * sy).round() as usize).min(fh - dh),
            );
            am::upsample_crop(m, mw, mh, fw, fh, x, y, dw, dh)
        };
        let mut uploads = pass::Uploads::new(self.shot.job, &self.shot.client);
        // --- frames and masks to the server (the last frame repeated up to the model's count)
        let mut original = Vec::new();
        for k in 0..n_model {
            let i = start + k.min(len - 1);
            self.shot.job.progress(Stage::Sending, k, n_model, "Sending frames and masks")?;
            if k < len {
                let fr = self.shot.frame(i)?;
                original = am::crop_rgb(&fr, w, cx, cy, cw, ch);
            }
            let o = &original;
            let m = &self.masks[i];
            for (folder, mfolder, dw, dh) in [("s1", "m1", w1, h1), ("s2", "m2", w2, h2)] {
                let px = if (dw, dh) == (cw, ch) {
                    o.clone()
                } else {
                    am::resample(o, cw, ch, 3, dw, dh)
                };
                shot::send(&mut uploads, &format!("{dir}/{folder}"), k, dw, dh, px)?;
                let gray = mask_at(m, dw, dh).into_iter().flat_map(|v| [v.clamp(0., 1.); 3]).collect();
                shot::send(&mut uploads, &format!("{dir}/{mfolder}"), k, dw, dh, gray)?;
            }
        }
        uploads.finish()?;

        let graph = erase_graph(&dir, w1, h1, w2, h2, n_model, self.shot.fps, &format!("{dir}/erase"));
        let pid = self.shot.submit(graph, &dir)?;
        let feather = (cw.max(ch) as f32 / 120.0).max(6.0);
        let mut out = Vec::new();
        self.shot.collect(&pid, "Filling the hole", "46", len, |k, im| {
            let (rw, rh) = (im.w as usize, im.h as usize);
            let rgb: Vec<_> = im.rgba.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect();
            let rgb = if (rw, rh) == (cw, ch) {
                rgb
            } else {
                am::resample(&rgb, rw, rh, 3, cw, ch)
            };
            let scene = to_scene(&rgb);
            let m = mask_at(&self.masks[start + k], cw, ch);
            let outside: Vec<bool> = m.par_iter().map(|v| *v <= 0.5).collect();
            let away = am::inside_distance(&outside, cw, ch);
            let grow = self.grow;
            let alpha: Vec<f32> = away.par_iter().map(|d| (1.0 - (d - grow) / feather).clamp(0.0, 1.0)).collect();
            out.push(
                scene
                    .par_chunks_exact(4)
                    .zip(alpha.par_iter())
                    .flat_map_iter(|(p, a)| [p[0] * a, p[1] * a, p[2] * a, *a])
                    .collect(),
            );
            Ok(())
        })?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_object_native_crop() {
        // a 400 px object in an 8K frame: native crop at the model size, inside the frame
        let (c, m) = plan(8192, 4320, [7000.0, 3500.0, 7400.0, 3900.0], 40.0);
        assert_eq!(m, (MW, MH));
        assert_eq!((c[2], c[3]), (MW, MH));
        assert!(c[0] + c[2] <= 8192 && c[1] + c[3] <= 4320);
        assert!(c[0] as f64 <= 7000.0 && (c[0] + c[2]) as f64 >= 7400.0);
    }

    #[test]
    fn large_object_whole_frame() {
        let (c, m) = plan(6008, 3168, [500.0, 300.0, 5000.0, 3000.0], 20.0);
        assert_eq!(c, [0, 0, 6008, 3168]);
        assert_eq!(m.1, 1024);
        assert_eq!(m.0 % 64, 0);
    }

    #[test]
    fn box_of_mask() {
        let mut m = vec![0f32; 100 * 50];
        m[10 * 100 + 20] = 1.0;
        m[30 * 100 + 60] = 1.0;
        let b = mask_box(&[m], 100, 50, 1000, 500).unwrap();
        assert_eq!(b, [200.0, 100.0, 610.0, 310.0]);
    }

    #[test]
    fn colours_back() {
        // the sRGB curve undone, grey stays grey
        let s = to_scene(&[0.5, 0.5, 0.5]);
        assert!((s[0] - 0.214).abs() < 0.01 && (s[0] - s[1]).abs() < 1e-3 && (s[1] - s[2]).abs() < 1e-3);
    }
}
