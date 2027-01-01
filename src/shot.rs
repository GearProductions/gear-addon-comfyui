//! The matte and patch models share the same shot boundaries and display encoding.
use crate::{
    comfy::{self, Client},
    config::unavailable,
    workflow::{
        encode::{self, Img},
        graph, input_port,
        manifest::{Encoding, FileKind, FrameMode, Frames, Input, Manifest},
        pass, plan,
    },
};
use gear_addon_live::{
    job::frame_path,
    program::{Fault, Job, Kind, Media, Port, Stage, Task},
};
use serde_json::{json, Value};
use std::path::Path;

pub const VIDEO_VAE: &str = "ltx-2.5-video-vae-conv-bf16.safetensors";

pub fn task(id: &str, title: &str, graph: Value, kind: Kind) -> Task {
    let revision = if kind == Kind::Mask { 4 } else { 2 };
    pass::settings(Task::new(id, title, format!("{revision}:{graph}")), false)
        .group("ComfyUI")
        .input(port(Kind::Clip, "clip", "Clip"))
        .output(
            Port::new(kind, "result", if kind == Kind::Clip { "Patch" } else { "Matte" }, &["exr", "npy"])
                .over_range()
                .space(space(kind)),
        )
}
pub fn port(kind: Kind, id: &str, label: &str) -> Port {
    input_port(kind, id, label, space(kind)).over_range()
}
fn space(kind: Kind) -> &'static str {
    if kind == Kind::Mask {
        "raw"
    } else {
        "srgb"
    }
}
pub fn loader(path: &str, fps: f64) -> Value {
    json!({"class_type": "LTXVLoadEXRSequence", "inputs": {
        "path": path, "frame_rate": fps, "frame_start": 0, "frame_cap": 0,
        "color_space": "acescct", "trim_to_8k1": false
    }})
}

pub fn saver(images: Value, prefix: &str) -> Value {
    json!({"class_type": "SaveImageAdvanced", "inputs": {
        "images": images, "filename_prefix": prefix, "format": "png",
        "format.bit_depth": "16-bit", "format.input_color_space": "sRGB"
    }})
}

pub fn send(uploads: &mut pass::Uploads, dir: &str, k: usize, width: usize, height: usize, values: Vec<f32>) -> Result<(), Fault> {
    let rgb = gear_addon_live::npy::Picture {
        width,
        height,
        channels: 3,
        values,
    };
    uploads.send(dir, k, "exr", |path| Ok(gear_addon_live::exr::write(path, &rgb, true)?))
}

pub fn builtins() -> [(&'static str, &'static str, Manifest); 2] {
    [
        ("matte", "Matte", requirements(&crate::matte::graph())),
        ("erase", "Erase", requirements(&crate::erase::graph())),
    ]
}
fn requirements(graph: &Value) -> Manifest {
    let mut m = Manifest::discover(graph, "");
    m.server
        .alternates
        .insert(format!("vae/{VIDEO_VAE}"), vec!["vae/ltx-2.5-video-vae-bf16.safetensors".into()]);
    m.inputs.clear();
    for (node, v) in graph.as_object().unwrap() {
        m.server.nodes.push(v["class_type"].as_str().unwrap().into());
        if v["class_type"] == "LTXVLoadEXRSequence" {
            m.inputs.push(Input {
                node: node.clone(),
                field: "path".into(),
                kind: FileKind::ExrSequence,
                encoding: Encoding::Srgb,
                ..Default::default()
            })
        }
    }

    m.server.nodes.sort();
    m.server.nodes.dedup();
    m
}
pub struct Shot<'a> {
    pub job: &'a Job,
    pub client: Client,
    pub root: pass::Folder,
    pub w: usize,
    pub h: usize,
    pub fps: f64,
    swaps: Vec<(String, String)>,
    paths: Vec<String>,
}

impl<'a> Shot<'a> {
    pub fn new(job: &'a Job, mut graph: Value) -> Result<Self, Fault> {
        let clip = job.input("clip")?;
        for media in job.request().inputs.values() {
            if (media.first, media.last) != (clip.first, clip.last) {
                return Err("Give the clip and mask the same range".into());
            }
        }
        let paths: Vec<_> = clip.paths().map(|(_, p)| p).collect();
        let first = encode::read(Path::new(&paths[0]))?;
        let (client, root) = pass::Folder::connect(job)?;
        job.progress(Stage::Preparing, 0, 0, "Checking nodes and models")?;
        let mut m = requirements(&graph);
        let mut info = pass::ServerInfo::default();
        info.load(&client, &graph, &m, || job.go())?;
        let swaps = graph::use_alternates(&mut graph, &mut m.server, &info.nodes, Some(&info.models));
        graph::validate(&graph, &m, &info.nodes, Some(&info.models)).map_err(unavailable)?;
        job.meta("models", serde_json::json!(m.server.models));
        Ok(Self {
            job,
            client,
            root,
            w: first.w as usize,
            h: first.h as usize,
            fps: clip.rate.unwrap_or(24.),
            swaps,
            paths,
        })
    }
    pub fn submit(&self, mut graph: Value, dir: &str) -> Result<String, Fault> {
        for (main, alt) in &self.swaps {
            graph::replace_loader(&mut graph, main, alt);
        }
        pass::submit(self.job, &self.client, &graph, dir)
    }
    pub fn frame(&self, i: usize) -> Result<Vec<f32>, Fault> {
        let mut img = encode::read(Path::new(&self.paths[i]))?;
        if (img.w as usize, img.h as usize) != (self.w, self.h) {
            return Err("The shot changes size".into());
        }
        encode::from_host(&mut img, Encoding::Srgb);
        Ok(img.rgba.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect())
    }
    pub fn collect(
        &self,
        pid: &str,
        label: &str,
        node: &str,
        len: usize,
        mut take: impl FnMut(usize, Img) -> Result<(), Fault>,
    ) -> Result<(), Fault> {
        let entry = pass::wait(self.job, &self.client, pid, label)?;
        let files = comfy::output_files(&entry, node);
        if files.len() < len {
            return Err(format!("The ComfyUI server returned {} frames, expected {len}", files.len()).into());
        }
        for (k, f) in files.iter().take(len).enumerate() {
            self.job.progress(Stage::Receiving, k, len, label.to_string())?;
            let data = self.client.download(
                f["filename"].as_str().unwrap(),
                f["subfolder"].as_str().unwrap_or(""),
                f["type"].as_str().unwrap_or("output"),
            )?;
            take(k, encode::read_image_bytes(f["filename"].as_str().unwrap(), &data, self.job.temp())?)?;
        }
        Ok(())
    }
    pub fn run<T>(
        &self,
        mut part: impl FnMut(usize, &plan::Pass) -> Result<Vec<Vec<T>>, Fault>,
        blend: impl Fn(&mut [T], Vec<T>, f32),
        finish: impl Fn(usize, Vec<T>) -> Result<Img, Fault>,
    ) -> Result<(), Fault> {
        let job = self.job;
        let plate = job.input("clip")?;
        let first = plate.first.unwrap();
        let kind = job.task().outputs[0].kind;
        let mut result = Media::frames(format!("result.####.{}", job.format("result")), first, plate.last.unwrap())
            .size(self.w as u32, self.h as u32)
            .space(space(kind));
        result.rate = plate.rate;
        result.pixel_aspect = plate.pixel_aspect;
        let passes = parts(self.paths.len());
        let mut carry = std::collections::BTreeMap::new();
        for (i, p) in passes.iter().enumerate() {
            let span = |a: f64, b: f64| job.span((i as f64 + a) / passes.len() as f64, (i as f64 + b) / passes.len() as f64);
            span(0., 0.9);
            job.progress(Stage::Preparing, 0, 0, format!("Part {} of {}", i + 1, passes.len()))?;
            let frames = part(i, p)?;
            span(0.9, 1.);
            for (k, mut data) in frames.into_iter().enumerate() {
                job.progress(Stage::Writing, k, p.len, "Writing frames")?;
                let idx = p.start + k;
                if let Some(prev) = carry.remove(&idx) {
                    blend(&mut data, prev, plan::fade_weight(idx, p.start, passes[i - 1].end() - p.start));
                }
                if passes.get(i + 1).is_some_and(|next| idx >= next.start) {
                    carry.insert(idx, data);
                    continue;
                }
                let mut frame = finish(idx, data)?;
                if kind == Kind::Clip {
                    encode::encode(&mut frame, Encoding::Srgb)?;
                    encode::to_host(&mut frame, Encoding::Srgb);
                }
                encode::write(&job.out(&frame_path(&result.path, first + idx as i32)), &frame.picture())?;
            }
        }
        job.give("result", result);
        job.progress(Stage::Writing, 1, 1, "Frames written")
    }
}

pub fn parts(n: usize) -> Vec<plan::Pass> {
    plan::passes(
        n,
        &Frames {
            mode: FrameMode::Overlap,
            chunk: 49,
            overlap: 8,
            ..Default::default()
        },
    )
}

pub fn mask(path: &str) -> Result<(usize, usize, Vec<f32>), Fault> {
    let img = encode::read(Path::new(path))?;
    Ok((img.w as usize, img.h as usize, img.rgba.as_chunks::<4>().0.iter().map(|p| p[0]).collect()))
}
