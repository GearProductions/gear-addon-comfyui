//! Top-down RGBA in the graph's encoding. Resize and blend in linear ACEScg.
use super::manifest::{Encoding, FileKind};
use gear_addon_live::{
    exr,
    npy::{self, Picture},
};
use std::path::Path;

/// An image: interleaved rgba f32, rows from the top.
#[derive(Clone, Debug, PartialEq)]
pub struct Img {
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<f32>,
}

impl Img {
    pub fn new(w: u32, h: u32, rgba: Vec<f32>) -> Img {
        debug_assert_eq!(rgba.len(), w as usize * h as usize * 4);
        Img { w, h, rgba }
    }

    #[cfg(test)]
    pub fn solid(w: u32, h: u32, c: [f32; 4]) -> Img {
        Img {
            w,
            h,
            rgba: c.iter().copied().cycle().take(w as usize * h as usize * 4).collect(),
        }
    }
}

/// sRGB (IEC 61966-2-1) or a Rec.709 display (BT.1886, gamma 2.4).
fn oetf(enc: Encoding, v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    match enc {
        Encoding::Srgb => {
            if v <= 0.003_130_8 {
                v * 12.92
            } else {
                1.055 * v.powf(1.0 / 2.4) - 0.055
            }
        }
        Encoding::Rec709 => v.powf(1.0 / 2.4),
        _ => v,
    }
}

/// Colours divided by alpha where it is between 0 and 1, so that a non-linear curve applies to
/// the colour itself; `premult` multiplies back.
fn unpremult(rgba: &mut [f32]) {
    rgba.as_chunks_mut::<4>().0.iter_mut().for_each(|p| {
        let a = p[3];
        if a > 0.0 && a < 1.0 {
            p[0] /= a;
            p[1] /= a;
            p[2] /= a;
        }
    });
}

fn premult(rgba: &mut [f32]) {
    rgba.as_chunks_mut::<4>().0.iter_mut().for_each(|p| {
        let a = p[3];
        if a > 0.0 && a < 1.0 {
            p[0] *= a;
            p[1] *= a;
            p[2] *= a;
        }
    });
}

const TO_709: [[f32; 3]; 3] = [
    [1.705052, -0.621792, -0.08326],
    [-0.130257, 1.140805, -0.010548],
    [-0.024003, -0.128969, 1.152972],
];
const TO_AP1: [[f32; 3]; 3] = [
    [0.613097, 0.339523, 0.04738],
    [0.070194, 0.916354, 0.013452],
    [0.020616, 0.10957, 0.869814],
];

fn matrix(p: &mut [f32], m: [[f32; 3]; 3]) {
    let c = m.map(|[r, g, b]| r * p[0] + g * p[1] + b * p[2]);
    p[..3].copy_from_slice(&c);
}

fn cct(x: f32) -> f32 {
    if x <= 0.0078125 {
        10.540_238 * x + 0.072_905_53
    } else {
        (x.log2() + 9.72) / 17.52
    }
}
fn linear(x: f32) -> f32 {
    if x <= 0.155_251_14 {
        (x - 0.072_905_53) / 10.540_238
    } else {
        (x * 17.52 - 9.72).exp2()
    }
}

pub fn encode(img: &mut Img, enc: Encoding) -> Result<(), String> {
    match enc {
        Encoding::Acescg => {}
        Encoding::Matte => return Err("Matte is an output encoding".into()),
        Encoding::Acescct => {
            unpremult(&mut img.rgba);
            for p in img.rgba.as_chunks_mut::<4>().0 {
                for v in &mut p[..3] {
                    *v = cct(*v)
                }
            }
            premult(&mut img.rgba);
        }
        _ => {
            unpremult(&mut img.rgba);
            for p in img.rgba.as_chunks_mut::<4>().0 {
                matrix(p, TO_709);
                for v in &mut p[..3] {
                    *v = oetf(enc, *v)
                }
                p[3] = p[3].clamp(0., 1.);
            }
        }
    }
    Ok(())
}

pub fn decode_host_mask(img: &mut Img) {
    for p in img.rgba.as_chunks_mut::<4>().0 {
        *p = [p[0].clamp(0., 1.); 4]
    }
}

/// The model's grey can be tinted. Its matte is in green.
pub fn model_matte(pixel: &[f32; 4]) -> f32 {
    pixel[1]
}

pub fn decode(img: &mut Img, enc: Encoding) {
    match enc {
        Encoding::Acescg => {}
        Encoding::Matte => {
            for p in img.rgba.as_chunks_mut::<4>().0 {
                *p = [model_matte(p).clamp(0., 1.); 4]
            }
        }
        Encoding::Acescct => {
            unpremult(&mut img.rgba);
            for p in img.rgba.as_chunks_mut::<4>().0 {
                for v in &mut p[..3] {
                    *v = linear(*v)
                }
            }
            premult(&mut img.rgba);
        }
        _ => {
            for p in img.rgba.as_chunks_mut::<4>().0 {
                for v in &mut p[..3] {
                    *v = if enc == Encoding::Rec709 {
                        v.max(0.).powf(2.4)
                    } else if *v <= 0.04045 {
                        *v / 12.92
                    } else {
                        ((*v + 0.055) / 1.055).powf(2.4)
                    }
                }
                matrix(p, TO_AP1)
            }
            premult(&mut img.rgba);
        }
    }
}

/// Graphs take straight display values. The host premultiplies every colour space.
pub fn from_host(img: &mut Img, enc: Encoding) {
    if matches!(enc, Encoding::Srgb | Encoding::Rec709) {
        unpremult(&mut img.rgba);
    }
}

pub fn to_host(img: &mut Img, enc: Encoding) {
    if matches!(enc, Encoding::Srgb | Encoding::Rec709) {
        premult(&mut img.rgba);
    }
}

/// Does the frame hold colour above display white (a value a display encoding clips)? Alpha is
/// not looked at; a little headroom is left for rounding.
pub fn above_white(img: &Img) -> bool {
    img.rgba.as_chunks::<4>().0.iter().any(|p| p[0] > 1.002 || p[1] > 1.002 || p[2] > 1.002)
}

/// Pads to (pw, ph) by repeating the last row / column.
pub fn pad(img: &Img, pw: u32, ph: u32) -> Img {
    if (pw, ph) == (img.w, img.h) {
        return img.clone();
    }
    let (w, h) = (img.w as usize, img.h as usize);
    let (pw, ph) = (pw.max(img.w) as usize, ph.max(img.h) as usize);
    let mut out = vec![0f32; pw * ph * 4];
    out.chunks_mut(pw * 4).enumerate().for_each(|(y, row)| {
        let sy = y.min(h - 1);
        let src = &img.rgba[sy * w * 4..(sy + 1) * w * 4];
        row[..w * 4].copy_from_slice(src);
        let last = &src[(w - 1) * 4..w * 4];
        for x in w..pw {
            row[x * 4..x * 4 + 4].copy_from_slice(last);
        }
    });
    Img {
        w: pw as u32,
        h: ph as u32,
        rgba: out,
    }
}

/// The top-left (w, h) of a padded image.
pub fn crop(img: &Img, w: u32, h: u32) -> Img {
    if (w, h) == (img.w, img.h) {
        return img.clone();
    }
    let (w, h) = (w.min(img.w) as usize, h.min(img.h) as usize);
    let pw = img.w as usize;
    let out: Vec<f32> = (0..h).flat_map(|y| img.rgba[y * pw * 4..y * pw * 4 + w * 4].iter().copied()).collect();
    Img {
        w: w as u32,
        h: h as u32,
        rgba: out,
    }
}

/// Contributions (source index, weight) of each destination sample along one axis: area
/// average when shrinking, linear interpolation when enlarging.
fn weights(n: usize, nn: usize) -> Vec<Vec<(usize, f32)>> {
    let scale = n as f64 / nn as f64;
    (0..nn)
        .map(|j| {
            if scale > 1.0 {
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

/// Separable resampling to (nw, nh).
pub fn resample(img: &Img, nw: u32, nh: u32) -> Img {
    if (nw, nh) == (img.w, img.h) {
        return img.clone();
    }
    let (w, h, nw, nh) = (img.w as usize, img.h as usize, nw.max(1) as usize, nh.max(1) as usize);
    let (wx, wy) = (weights(w, nw), weights(h, nh));
    let mut tmp = vec![0f32; nw * h * 4];
    tmp.chunks_mut(nw * 4).enumerate().for_each(|(y, row)| {
        let s = &img.rgba[y * w * 4..(y + 1) * w * 4];
        for (x, ws) in wx.iter().enumerate() {
            for k in 0..4 {
                row[x * 4 + k] = ws.iter().map(|&(i, wt)| s[i * 4 + k] * wt).sum();
            }
        }
    });
    let mut out = vec![0f32; nw * nh * 4];
    out.chunks_mut(nw * 4).enumerate().for_each(|(y, row)| {
        for &(i, wt) in &wy[y] {
            let s = &tmp[i * nw * 4..(i + 1) * nw * 4];
            for (o, v) in row.iter_mut().zip(s) {
                *o += v * wt;
            }
        }
    });
    Img {
        w: nw as u32,
        h: nh as u32,
        rgba: out,
    }
}

/// Mixes `a` and `b`: a × (1 − t) + b × t.
pub fn mix(a: &Img, b: &Img, t: f32) -> Img {
    let rgba = a.rgba.iter().zip(b.rgba.iter()).map(|(x, y)| x * (1.0 - t) + y * t).collect();
    Img { w: a.w, h: a.h, rgba }
}

// ------------------------------------------------------------------------------- files --

/// File extension of a kind's frames (a video: the clip;
/// an image: its encoding decides, see `image_extension`).
pub fn extension(kind: FileKind) -> &'static str {
    match kind {
        FileKind::ExrSequence => "exr",
        FileKind::PngSequence | FileKind::Image => "png",
        FileKind::Video => "mov",
        FileKind::Text => unreachable!("text travels inline"),
    }
}

/// File extension of a one-picture input: a display encoding (sRGB, Rec.709) fits a 16-bit PNG
/// as the PNG sequences do; linear or log values need the EXR half of the EXR sequences.
pub fn image_extension(enc: Encoding) -> &'static str {
    match enc {
        Encoding::Srgb | Encoding::Rec709 => "png",
        _ => "exr",
    }
}

/// Writes a frame as the file `path`'s extension says: EXR half, or a 16-bit PNG.
pub fn write_image(path: &Path, img: &Img) -> Result<(), String> {
    if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("exr")) {
        write_exr(path, img)
    } else {
        write_png16(path, img)
    }
}

/// Writes a frame as an EXR half.
pub fn write_exr(path: &Path, img: &Img) -> Result<(), String> {
    exr::write(path, &img.clone().picture(), true).map_err(|e| e.to_string())
}

/// Writes a frame as a 16-bit RGB PNG (values clamped to 0..1).
pub fn write_png16(path: &Path, img: &Img) -> Result<(), String> {
    let bytes = encode_png16(img)?;
    std::fs::write(path, bytes).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn encode_png16(img: &Img) -> Result<Vec<u8>, String> {
    let (w, h) = (img.w as usize, img.h as usize);
    let mut data = vec![0u8; w * h * 3 * 2];
    data.chunks_mut(w * 6).enumerate().for_each(|(y, row)| {
        for x in 0..w {
            let p = &img.rgba[(y * w + x) * 4..(y * w + x) * 4 + 3];
            for k in 0..3 {
                let v = (p[k].clamp(0.0, 1.0) * 65535.0 + 0.5) as u16;
                row[x * 6 + k * 2..x * 6 + k * 2 + 2].copy_from_slice(&v.to_be_bytes());
            }
        }
    });
    rgb_png(img.w, img.h, png::BitDepth::Sixteen, &data)
}

pub fn rgb_png(width: u32, height: u32, depth: png::BitDepth, data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, width, height);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(depth);
    enc.set_compression(png::Compression::Fast);
    let mut wr = enc.write_header().map_err(|e| e.to_string())?;
    wr.write_image_data(data).map_err(|e| e.to_string())?;
    wr.finish().map_err(|e| e.to_string())?;
    Ok(out)
}

impl Img {
    pub fn picture(self) -> Picture {
        Picture {
            width: self.w as usize,
            height: self.h as usize,
            channels: 4,
            values: self.rgba,
        }
    }
    fn from_picture(p: Picture) -> Result<Self, String> {
        if p.width == 0 || p.height == 0 || !(1..=4).contains(&p.channels) {
            return Err("Expected one to four channels in a non-empty image".into());
        }
        let rgba = if p.channels == 4 {
            p.values
        } else {
            p.values
                .chunks_exact(p.channels)
                .flat_map(|c| match c {
                    [r, g, b] => [*r, *g, *b, 1.],
                    [v, a] => [*v, *v, *v, *a],
                    _ => [c[0], c[0], c[0], 1.],
                })
                .collect()
        };
        Ok(Self::new(p.width as u32, p.height as u32, rgba))
    }
}

pub fn read(path: &Path) -> Result<Img, String> {
    let p = if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("exr")) {
        exr::read(path)
    } else {
        npy::read(path)
    };
    Img::from_picture(p.map_err(|e| format!("Cannot read frame: {e}"))?)
}
pub fn write(path: &Path, p: &Picture) -> Result<(), String> {
    if path.extension().is_some_and(|e| e == "exr") {
        exr::write(path, p, false)
    } else {
        npy::write(path, p)
    }
    .map_err(|e| e.to_string())
}
pub fn read_png(bytes: &[u8]) -> Result<Img, String> {
    let mut d = png::Decoder::new(std::io::Cursor::new(bytes));
    d.set_transformations(png::Transformations::EXPAND);
    let mut r = d.read_info().map_err(|e| e.to_string())?;
    let mut buf = vec![0; r.output_buffer_size().ok_or("PNG is too large")?];
    let info = r.next_frame(&mut buf).map_err(|e| e.to_string())?;
    buf.truncate(info.buffer_size());
    let values = if info.bit_depth == png::BitDepth::Sixteen {
        buf.as_chunks::<2>()
            .0
            .iter()
            .map(|p| u16::from_be_bytes([p[0], p[1]]) as f32 / 65535.)
            .collect()
    } else {
        buf.into_iter().map(|b| b as f32 / 255.).collect()
    };
    Img::from_picture(Picture {
        width: info.width as usize,
        height: info.height as usize,
        channels: info.color_type.samples(),
        values,
    })
}
pub fn read_image_bytes(name: &str, bytes: &[u8], scratch: &Path) -> Result<Img, String> {
    match name.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
        "png" => read_png(bytes),
        "exr" => {
            let path = scratch.join("received.exr");
            std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
            read(&path)
        }
        _ => Err("Expected PNG or EXR frames from the server".into()),
    }
}
/// Frame rate as an exact fraction: 23.976 → (24000, 1001), 119.88 → (120000, 1001), 25 → (25, 1).
pub fn fps_fraction(fps: f32) -> (i32, i32) {
    let fps = if fps > 0.0 { fps } else { 24.0 };
    if (fps - 23.976).abs() < 0.01 {
        (24000, 1001)
    } else if (fps - 29.97).abs() < 0.01 {
        (30000, 1001)
    } else if (fps - 59.94).abs() < 0.01 {
        (60000, 1001)
    } else if (fps - 119.88).abs() < 0.01 {
        (120000, 1001)
    } else if (fps.fract()).abs() < 1e-4 {
        (fps.round() as i32, 1)
    } else {
        ((fps * 1000.0).round() as i32, 1000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_display_values_are_premultiplied() {
        for enc in [Encoding::Srgb, Encoding::Rec709] {
            let mut img = Img::solid(1, 1, [0.25, 0.125, 0.375, 0.5]);
            let src = img.clone();
            from_host(&mut img, enc);
            assert_eq!(img.rgba, [0.5, 0.25, 0.75, 0.5]);
            to_host(&mut img, enc);
            assert_eq!(img, src);
        }
    }

    fn close(a: &[f32], b: &[f32], tol: f32) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() <= tol)
    }

    #[test]
    fn display_encodings_round_trip() {
        let src = Img::new(2, 1, vec![0.18, 0.05, 0.6, 1.0, 0.2, 0.1, 0.05, 0.5]);
        for enc in [Encoding::Srgb, Encoding::Rec709] {
            let mut e = src.clone();
            encode(&mut e, enc).unwrap();
            assert!(e.rgba.iter().all(|v| (0.0..=1.0).contains(v)), "{enc:?}: {:?}", e.rgba);
            decode(&mut e, enc);
            assert!(close(&e.rgba, &src.rgba, 2e-4), "{enc:?}: {:?}", e.rgba);
        }
        // 18 % grey in ACEScg is about 0.18 linear Rec.709 → 0.46 in sRGB
        let mut g = Img::solid(1, 1, [0.18, 0.18, 0.18, 1.0]);
        encode(&mut g, Encoding::Srgb).unwrap();
        assert!((g.rgba[0] - 0.4613).abs() < 0.01, "{:?}", g.rgba);
        let mut a = src.clone();
        encode(&mut a, Encoding::Acescg).unwrap();
        assert_eq!(a, src);
        encode(&mut a, Encoding::Acescct).unwrap();
        decode(&mut a, Encoding::Acescct);
        assert!(close(&a.rgba, &src.rgba, 2e-6));
    }

    #[test]
    fn matte_is_its_green() {
        let mut m = Img::new(2, 1, vec![0.9, 0.25, 0.1, 1.0, 0.0, 1.2, 0.0, 1.0]);
        decode(&mut m, Encoding::Matte);
        assert_eq!(m.rgba, vec![0.25, 0.25, 0.25, 0.25, 1.0, 1.0, 1.0, 1.0]);
        assert!(encode(&mut m, Encoding::Matte).is_err(), "never sent to the server");
    }

    #[test]
    fn server_png_uses_green_for_the_matte() {
        let png = encode_png16(&Img::solid(1, 1, [0.25, 0.5, 0.75, 1.])).unwrap();
        let mut frame = read_png(&png).unwrap();
        decode(&mut frame, Encoding::Matte);
        assert_eq!(frame.rgba, [32768. / 65535.; 4]);
    }

    #[test]
    fn host_mask_uses_the_first_channel() {
        let mut mask = Img::solid(1, 1, [0.25, 0.5, 0.75, 1.]);
        decode_host_mask(&mut mask);
        assert_eq!(mask.rgba, [0.25; 4]);
    }

    #[test]
    fn pad_crop_resample() {
        let img = Img::new(2, 2, vec![1.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0]);
        let p = pad(&img, 4, 3);
        assert_eq!((p.w, p.h), (4, 3));
        assert_eq!(&p.rgba[12..16], &[0.0, 1.0, 0.0, 1.0], "right edge repeated");
        assert_eq!(&p.rgba[2 * 16..2 * 16 + 4], &[0.0, 0.0, 1.0, 1.0], "bottom row repeated");
        assert_eq!(crop(&p, 2, 2), img);
        let big = resample(&img, 4, 4);
        assert_eq!((big.w, big.h), (4, 4));
        let back = resample(&big, 2, 2);
        let mean = |v: &[f32]| v.iter().step_by(4).sum::<f32>() / (v.len() / 4) as f32;
        assert!((mean(&back.rgba) - mean(&img.rgba)).abs() < 0.05);
        let m = mix(&img, &crop(&p, 2, 2), 0.5);
        assert_eq!(m, img);
        assert_eq!(fps_fraction(24.0), (24, 1));
        assert_eq!(fps_fraction(23.976), (24000, 1001));
        assert_eq!(fps_fraction(119.88), (120000, 1001));
        assert_eq!(fps_fraction(25.5), (25500, 1000));
    }

    #[test]
    fn files_round_trip() {
        let d = std::env::temp_dir().join(format!("gear_wf_encode_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let img = Img::new(3, 2, (0..24).map(|i| (i % 7) as f32 / 7.0).collect());
        write(&d.join("a.npy"), &img.clone().picture()).unwrap();
        assert_eq!(read(&d.join("a.npy")).unwrap(), img);
        write_exr(&d.join("a.exr"), &img).unwrap();
        let back = read(&d.join("a.exr")).unwrap();
        assert_eq!((back.w, back.h), (3, 2));
        assert!(close(&back.rgba, &img.rgba, 1e-3));
        let png = encode_png16(&img).unwrap();
        let back = read_png(&png).unwrap();
        assert_eq!((back.w, back.h), (3, 2));
        for (i, (a, b)) in back.rgba.iter().zip(&img.rgba).enumerate() {
            if i % 4 == 3 {
                assert_eq!(*a, 1.0, "RGB PNG: alpha 1");
            } else {
                assert!((a - b).abs() < 2e-5);
            }
        }
        let viaext = read_image_bytes("x.png", &png, &d).unwrap();
        assert_eq!(viaext.w, 3);
        assert!(read_image_bytes("x.bin", b"", &d).is_err());
        // one picture: a PNG for a display encoding, an EXR half for linear or log values
        assert_eq!((image_extension(Encoding::Srgb), image_extension(Encoding::Rec709)), ("png", "png"));
        assert_eq!((image_extension(Encoding::Acescg), image_extension(Encoding::Acescct)), ("exr", "exr"));
        write_image(&d.join("one.exr"), &img).unwrap();
        assert!(close(&read(&d.join("one.exr")).unwrap().rgba, &img.rgba, 1e-3));
        write_image(&d.join("one.png"), &img).unwrap();
        assert_eq!(read_png(&std::fs::read(d.join("one.png")).unwrap()).unwrap().w, 3);
        let _ = std::fs::remove_dir_all(&d);
    }
}
