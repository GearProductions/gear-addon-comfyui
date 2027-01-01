use super::{
    encode::{self, Img},
    graph,
    library::Workflow,
    manifest::{Encoding, FileKind, FrameMode, Input, Output},
    movie::Movie,
    pass, plan,
    tasks::{id, result_id},
};
use crate::comfy::{self, Client};
use gear_addon_live::{
    job::frame_path,
    program::{Code, Fault, Job, Kind, Media, Stage},
};
use serde_json::{json, Value};
use std::{fs::File, path::Path, time::Instant};

/// A pass exchanges frames with a graph through its loader and saver.
trait Transport {
    fn send(&self, input: &Input, folder: &str, count: usize, frame: &mut dyn FnMut(usize) -> Result<Img, Fault>) -> Result<String, Fault>;
    fn receive(
        &self,
        out: &Output,
        folder: &str,
        entry: &Value,
        count: usize,
        place: &mut dyn FnMut(usize, Img) -> Result<(), String>,
    ) -> Result<(), Fault>;
}

struct Files<'a> {
    job: &'a Job,
    client: &'a Client,
    fps: f32,
    padded: (u32, u32),
}
impl Transport for Files<'_> {
    fn send(&self, input: &Input, folder: &str, count: usize, frame: &mut dyn FnMut(usize) -> Result<Img, Fault>) -> Result<String, Fault> {
        let dir = format!("{folder}/{}", input.name);
        let mut next = |i| {
            self.job
                .progress(Stage::Sending, i, count, format!("Sending {} frame {} of {count}", input.name, i + 1))?;
            frame(i)
        };
        if input.kind == FileKind::Video {
            let path = self.job.temp().join("clip.mov");
            let mut writer = Movie::new(File::create(&path)?, self.padded, self.fps, input.encoding)?;
            for i in 0..count {
                writer.frame(&next(i)?)?;
            }
            drop(writer.finish()?);
            self.job.go()?;
            self.client.upload_file(&path, "clip.mov", &dir)?;
            return Ok(format!("{dir}/clip.mov"));
        }
        let still = input.kind == FileKind::Image;
        let ext = if still {
            encode::image_extension(input.encoding)
        } else {
            encode::extension(input.kind)
        };
        let mut uploads = pass::Uploads::new(self.job, self.client);
        for i in 0..count {
            uploads.send(&dir, i, ext, |path| Ok(encode::write_image(path, &next(i)?)?))?;
        }
        uploads.finish()?;
        Ok(if still { format!("{dir}/{}", pass::frame_name(0, ext)) } else { dir })
    }
    fn receive(
        &self,
        out: &Output,
        folder: &str,
        entry: &Value,
        count: usize,
        place: &mut dyn FnMut(usize, Img) -> Result<(), String>,
    ) -> Result<(), Fault> {
        let listed = comfy::output_files(entry, &out.node);
        let got = pass::output_frames(self.client, &listed, out.kind, folder, count, &mut |i, name, bytes| {
            self.job
                .progress(Stage::Receiving, i, count, format!("Receiving frame {} of {count}", i + 1))
                .map_err(|e| e.to_string())?;
            place(i, encode::read_image_bytes(name, &bytes, self.job.temp())?)
        })?;
        if got < count {
            return Err(
                Fault::from(format!("The ComfyUI server returned {got} frames from {}, {count} expected", out.node))
                    .fix("Check the output node and its frame count"),
            );
        }
        Ok(())
    }
}

fn check(job: &Job, client: &Client, w: &mut Workflow, params: &graph::WorkflowParams) -> Result<(), Fault> {
    job.progress(Stage::Preparing, 0, 0, "Checking the workflow on the ComfyUI server")?;
    let mut info = pass::ServerInfo::default();
    let validate = |wf: &mut Workflow, params: &graph::WorkflowParams, info: &pass::ServerInfo| -> Result<_, String> {
        let swaps = graph::use_alternates(&mut wf.graph, &mut wf.manifest.server, &info.nodes, Some(&info.models));
        let dry = graph::prepare(wf, params, &[], "output", 1, &mut |_| 0)?;
        graph::validate(&dry, &wf.manifest, &info.nodes, Some(&info.models))?;
        Ok(swaps)
    };
    info.load(client, &w.graph, &w.manifest, || job.go())?;
    match validate(w, params, &info) {
        Ok(swaps) => {
            for (a, b) in swaps {
                job.warn(format!("Using the declared model {b} for {a}"));
            }
        }
        Err(reason) => {
            for (name, label, _) in w.pipelines() {
                if name == w.pipeline {
                    continue;
                }
                let mut other = w.for_pipeline(&name);
                info.load(client, &other.graph, &other.manifest, || job.go())?;
                if validate(&mut other, &Default::default(), &info).is_ok() {
                    return Err(Fault::new(
                        Code::Unavailable,
                        reason,
                        format!("Request {label} ({}) on this server", id(&other)),
                    ));
                }
            }
            return Err(Fault::new(Code::Unavailable, reason, "Check nodes and model files in the ComfyUI panel"));
        }
    }
    Ok(())
}

pub fn run(job: &Job, mut w: Workflow) -> Result<(), Fault> {
    let (client, root) = pass::Folder::connect(job)?;
    let client = &client;
    if w.manifest.is_still() {
        return super::still::run(job, client, &root.name, w);
    }
    // The graph uses the same typed values whether an extra was added at its default or omitted.
    let mut params = job.request().settings.clone();
    for s in job.task().settings.iter().filter(|s| s.extra) {
        params.entry(s.id.clone()).or_insert_with(|| s.default.clone());
    }
    check(job, client, &mut w, &params)?;
    let m = &w.manifest;
    let f = &m.frames;
    let inputs = &job.request().inputs;
    let primary = job
        .task()
        .inputs
        .iter()
        .find(|p| matches!(p.kind, Kind::Picture | Kind::Clip))
        .ok_or("The graph needs an image or clip loader")?;
    let plate = job.input(&primary.id)?;
    let range = inputs.values().find(|i| i.first.is_some());
    let first = range.and_then(|m| m.first).unwrap_or(1);
    let n = range.map_or_else(|| job.integer("frame-count") as usize, Media::count);
    let last = first.checked_add((n - 1) as i32).ok_or("Invalid frame range")?;
    let initial = encode::read(Path::new(&plate.paths().next().unwrap().1))?;
    let size = (initial.w, initial.h);
    drop(initial);
    let fitted = plan::fitted_size(size.0, size.1, f)?;
    let padded = plan::padded_size(fitted.0, fitted.1, f.multiple);
    let mut paths = std::collections::BTreeMap::new();
    for (name, media) in inputs {
        if media.first.is_some() && (media.first != Some(first) || media.last != Some(last)) {
            return Err("Give every clip the same range".into());
        }
        paths.insert(name.as_str(), media.paths().map(|(_, p)| p).collect::<Vec<_>>());
    }
    let files = Files {
        job,
        client,
        fps: f.fps,
        padded,
    };
    let passes = plan::passes(n, f);
    let mut clipped = false;
    let mut times = [0.; 3];
    let mut results: Vec<_> = m
        .outputs
        .iter()
        .enumerate()
        .map(|(i, out)| {
            let id = result_id(i);
            let mut media = Media::frames(format!("{id}.####.{}", job.format(&id)), first, last).space(out.encoding.space());
            media.rate = plate.rate.or(Some(f.fps as f64));
            media.pixel_aspect = plate.pixel_aspect;
            media
        })
        .collect();
    let carry = |i, j| job.temp().join(format!("carry-{i}-{j}.npy"));
    for (k, p) in passes.iter().enumerate() {
        let span = |a: f64, b: f64| job.span((k as f64 + a) / passes.len() as f64, (k as f64 + b) / passes.len() as f64);
        let folder = format!("{}/p{k}", root.name);
        let output = format!("{folder}/out");
        let mut sent = Vec::new();
        let t = Instant::now();
        for (i, input) in m.inputs.iter().enumerate() {
            let portion = 0.25 / m.inputs.len() as f64;
            span(i as f64 * portion, (i + 1) as f64 * portion);
            let prefix = input.name == "prefix";
            if prefix && !graph::uses_prefix(m) {
                continue;
            }
            let count = if prefix {
                if p.prefix == 0 {
                    plan::stand_in_count(p, f.prefix)
                } else {
                    p.prefix
                }
            } else if input.kind == FileKind::Image {
                1
            } else {
                p.model_len
            };
            let name = if prefix { "A" } else { &input.name };
            let path = files.send(input, &folder, count, &mut |j| {
                let idx = p.start + j.min(p.len - 1);
                let carried = prefix && p.prefix > 0;
                let mut img = if carried {
                    encode::read(&carry(0, idx))?
                } else {
                    let mut img = encode::read(Path::new(&paths[name][if input.kind == FileKind::Image { 0 } else { idx }]))?;
                    if (img.w, img.h) != size {
                        return Err(format!(
                            "Input {name} has a different size at frame {}. Give every input the plate's dimensions.",
                            idx as i32 + first
                        )
                        .into());
                    }
                    if name == "mask" {
                        encode::decode_host_mask(&mut img);
                    } else {
                        encode::from_host(&mut img, input.encoding);
                        if fitted != size {
                            encode::decode(&mut img, input.encoding);
                        }
                    }
                    img
                };
                if (img.w, img.h) != fitted {
                    img = encode::resample(&img, fitted.0, fitted.1)
                }
                if name != "mask" && (carried || fitted != size) {
                    clipped |= matches!(input.encoding, Encoding::Srgb | Encoding::Rec709) && encode::above_white(&img);
                    encode::encode(&mut img, input.encoding)?;
                }
                if fitted == padded {
                    Ok(img)
                } else {
                    Ok(encode::pad(&img, padded.0, padded.1))
                }
            })?;
            sent.push((input.name.clone(), path));
        }
        times[0] += t.elapsed().as_secs_f64();
        span(0.25, 0.75);
        let t = Instant::now();
        let graph = graph::prepare(&w, &params, &sent, &output, p.model_len, &mut |name| job.seed(name))?;
        let pid = pass::submit(job, client, &graph, &folder)?;
        let entry = pass::wait(job, client, &pid, &format!("Pass {} of {}", k + 1, passes.len()))?;
        times[1] += t.elapsed().as_secs_f64();
        let t = Instant::now();
        for (i, out) in m.outputs.iter().enumerate() {
            let portion = 0.25 / m.outputs.len() as f64;
            span(0.75 + i as f64 * portion, 0.75 + (i + 1) as f64 * portion);
            let result = &mut results[i];
            let mut writes = pass::Writes::default();
            files.receive(out, &graph::output_folder(&output, i), &entry, p.len, &mut |j, img| {
                let idx = p.start + j;
                if idx < p.fresh_from {
                    return Ok(());
                }
                let (keep, dest) = plan::result_geometry(size, fitted, padded, (img.w, img.h));
                if result.width.is_some() && (result.width, result.height) != (Some(dest.0), Some(dest.1)) {
                    return Err("The ComfyUI server returned frames of several sizes".into());
                }
                result.width = Some(dest.0);
                result.height = Some(dest.1);
                let mut img = if keep == (img.w, img.h) {
                    img
                } else {
                    encode::crop(&img, keep.0, keep.1)
                };
                let blend = f.mode == FrameMode::Overlap && k > 0 && idx < passes[k - 1].end();
                let save = passes.get(k + 1).is_some_and(|next| next.frames().contains(&idx));
                let linear = blend || save || dest != keep;
                if linear || out.encoding == Encoding::Matte {
                    encode::decode(&mut img, out.encoding);
                }
                if blend {
                    let prev = encode::read(&carry(i, idx))?;
                    if (img.w, img.h) != (prev.w, prev.h) {
                        return Err("Overlapping frames differ in size".into());
                    }
                    img = encode::mix(&prev, &img, plan::fade_weight(idx, p.start, passes[k - 1].end() - p.start));
                }
                if save {
                    encode::write(&carry(i, idx), &img.clone().picture())?;
                    if f.mode == FrameMode::Overlap {
                        return Ok(());
                    }
                }
                if dest != (img.w, img.h) {
                    img = encode::resample(&img, dest.0, dest.1)
                }
                if linear && out.encoding != Encoding::Matte {
                    encode::encode(&mut img, out.encoding)?;
                }
                let (path, encoding) = (job.out(&frame_path(&result.path, first + idx as i32)), out.encoding);
                writes.push(std::mem::size_of_val(&img.rgba[..]), move || {
                    encode::to_host(&mut img, encoding);
                    encode::write(&path, &img.picture())
                })
            })?;
            writes.finish()?;
        }
        times[2] += t.elapsed().as_secs_f64();
    }
    if clipped {
        job.warn("Display encoding clips highlights. Use an HDR variant to keep them.")
    }
    for (step, seconds) in ["sending", "running", "receiving"].into_iter().zip(times) {
        job.time(step, seconds)
    }
    job.meta("pipeline", json!(w.pipeline));
    job.meta("models", json!(m.server.models));
    for (i, result) in results.into_iter().enumerate() {
        job.give(&result_id(i), result)
    }
    job.progress(Stage::Writing, n, n, "Frames written")
}
