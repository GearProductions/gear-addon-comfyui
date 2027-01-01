# ComfyUI

This Gear add-on edits stills, writes prompts, restores clips, makes mattes
and fills masked areas on a local or remote server.
It communicates with ComfyUI over its network interface, does not contain
ComfyUI and is not affiliated with or endorsed by its makers.

## Build and test

From the repository root, run

```sh
cargo build --release --locked
cargo test --locked
```

The tests use a local test server. You do not need ComfyUI or a graphics card.

## Pack or try the add-on

Create a folder called `comfyui`. Copy `addon.toml`, `data/`, `LICENSE` and
`NOTICE` into it. Put the release binary `gear-addon-comfyui` (`.exe` on
Windows) in `comfyui/bin/`. Cargo normally puts it in `target/release/`.
For distribution, put third-party licence texts in `THIRD-PARTY-NOTICES.txt`
as described in [NOTICE](NOTICE).

Build the [gear-addons](https://github.com/GearProductions/gear-addons/tree/v0.7.0)
tool with `cargo build --release -p gear-addon-cli` in that repository. With
the tool on your path, run `gear-addon pack comfyui -o .` from the parent folder.

To try the unpacked add-on, set `GEAR_ADDONS` to the full path of the folder
containing `addon.toml`, then start your Gear application.

## Run a job

Choose a variant, a server and the input frames in the host application's
job controls. Each variant keeps
its own results. If the server lacks a required node or model, the job stops
before uploading. Clip jobs suggest a usable variant when one exists.

## Still pictures and prompts

Each task takes one prepared `image`. Picture inputs are RGB8 PNG files in
`srgb`. The add-on preserves the pixel codes, strips metadata and uploads each
picture under a fresh opaque name to server temp. Text ports carry inline
words. The app supplies final text, including any locked rows or guide clauses.

| Task | Other inputs → output | Model and controls |
| --- | --- | --- |
| `klein.draft` | `prompt` → `result` | Distilled FLUX 3 Klein, 8 steps, CFG 1, zero negative |
| `klein.full` | `prompt` → `result` | Full Klein, 28 steps, CFG 3.5, explicit negative |
| `prompt.klein` | `system`, `request` → `text` | Klein Qwen 3.5 9B, greedy, 3584 tokens, plain or locked |
| `qwen21.turbo` | `prompt`, optional `clay` and `albedo` together → `result` | Qwen Image 2.1 Turbo, 8 fixed steps, CFG 1 |
| `qwen21.base` | Same as Turbo → `result` | Qwen Image 2.1, 25 steps, CFG 1 |
| `zimage.turbo` | `prompt` → `result` | Z-Image Turbo, 9 steps, CFG 1, zero negative |
| `zimage.full` | `prompt` → `result` | Z-Image, 30 steps, CFG 4, explicit negative |
| `qwen2511.draft` | `prompt` → `result` | Qwen Image Edit 2511 with Anything2Real then Lightning, 4 steps, CFG 1 |
| `qwen2511.full` | `prompt` → `result` | Qwen Image Edit 2511 with Anything2Real, 40 steps, CFG 4 |
| `moss.edit` | `prompt` → `result` | MOSS SFT plus edit LoRA. `freedom` 0.3–1 (0.8), `steps` 12–60 (30), `guidance` 1.5–6 (4). Starts from noise at 0.999 and above |
| `prompt.moss` | `system`, `request` → `text` | MOSS Qwen 3.5 9B, greedy, 1024 tokens. Include subject rule, setting and look |

For Z-Image and Qwen Edit 2511, prepare the picture at the desired output
size. To match Render, scale to the desired long side and round each dimension
to the nearest multiple of 16, with a minimum of 256 pixels.

- For Z-Image, describe the desired picture. `freedom` (0–1, default 0.6)
  sets denoise with a lower limit of 0.05. Even at 1 the sampler takes the
  encoded picture. Put user LoRAs in `z_image/`.
- For Qwen Edit 2511, give the final edit instruction. Both variants sample
  from noise and use the picture as a reference. `anything2real` (0–1,
  default 0.85) sets the adapter strength. Put user LoRAs in `qwen_image_edit/`.

Image tasks take an integer `seed` from 0 to 999999999 (default 0). For a new
seed the host draws one before submitting. Optional `loras` is a text setting
containing an ordered JSON list, for example
`[{"name":"flux3_klein/soft.safetensors","strength":1}]`. Names are relative
to the server's LoRA folder. Strengths range from −2 to 2 (default 1). Omit disabled
entries. Zero is skipped. User LoRAs load in order before any preset adapters,
with strengths rounded to 0.001. The add-on uses the server's path separators.

Install the files listed in the preset manifests on the server. No download
locations or release dates are verified for these files. Where offered,
`diffusion_models` and `text_encoders` select an exact listed folder/file.
`auto` tries the primary file first, then its declared alternate, and records
the choice in `outcome.used`. Pin each available choice for reproducible cache
keys. A cached `auto` result does not recheck the server's inventory.
To match Render's fixed weights, pin the primary files.

### In an app

1. Open `gear.comfyui` with [Jobs](https://github.com/GearProductions/gear-addons/blob/v0.7.0/docs/JOBS.md#in-an-application) and read its listing.
2. Set `Request.task` and the listed hash. Choose a folder per result and reuse it for cache hits.
3. For local work set `target = "local"` and enforce `local_only = true` (the default).
4. Only a host allowing another machine may set `local_only = false` and name a permitted target. Redirects are disabled.
5. Give `image` as `Media::file(path).space("srgb")`. Qwen 2.1 guides must match its size.
6. For a writer, pass `system` and `request` as `Media::words` and read `outcome.outputs["text"].text`.
7. Reconcile locked boxes or splice the description in the app, then pass the final `prompt` as words.
8. Set the seed, weights and edit controls. Set `formats["result"] = "exr"` for f32 sRGB codes.
9. Call `jobs.start`, keep the run for progress and use `run.cancel()` to stop it.
10. Read `result` at its reported width and height. The default file is the original preview PNG.

## For an application that shares the graphics card

Use the add-on's commands (`gear-addon command list gear.comfyui` shows them)
on the panel's session, even when it is closed. They control the configured local server.

1. Read `server_status` for `installed`, `linked`, `address`, `running`, `reserve_gb`
   and `open_to_network`. The `started_by` field is `addon` if this add-on started
   the server, `external` if another process started it, or `null` if no server
   is detected. When available, `vram_free` reports free bytes on the first
   device and `loaded_models` lists resident models.
2. Call `server_start` with e.g. `{"reserve_gb": 3.5}` to leave space for the scene
   (default 0). Poll `server_status` until `ready`. An existing add-on server with
   too little reserved returns `reserve_too_low`. Start and stop return `not_owned`
   for an external server. No command restarts one.
3. Turn `local_only` on (the default for pictures, not for clips). Check the local target's `sends_outside` flag before submitting.
   An open or unknown listener fails before upload with `unavailable` and
   `message.id = "server_open_to_network"`. Turn off **Accept connections from
   other computers** and restart the server. This setting is shared by all applications.
4. Set `unload_after` (default off) for best-effort cleanup after success, failure or
   cancellation. Or call `unload` and check `requested` for the flags accepted by
   `/free`. Memory can take time to return. Both `unload` and `server_stop` require
   an idle server and refuse running or queued work with `server_busy`. A server that no longer
   answers gives `queue_unknown`. `server_stop` with `{"force": true}` stops it all the same.

## Choose a clip preset

| Preset | What it does |
| --- | --- |
| Alpha Gen | Makes a subject matte without a prompt. |
| Clean Plate | Removes moving subjects and fills in the background. |
| Colorize | Colours monochrome footage using your scene and colour descriptions. |
| Day to Night | Relights daylight footage as a night scene. |
| Deblur | Sharpens out-of-focus footage. |
| Decompress | Reduces compression blocks, ringing and colour bleed. |
| Deinterlace | Rebuilds progressive frames from interlaced or ghosted footage. |
| Motion Deblur | Reduces streaks from camera or subject motion. |
| Refine | Rebuilds fine detail and texture at Full HD, 4K or 8K. |
| Restore | Cleans up scratches, flicker and colour casts in archive footage. |
| SDR to HDR | Expands SDR to HDR with optional 4K or 8K upscaling. |
| Water | Adds moving water, rain or splashes to a shot. |

Convert the pictures in the host before running a job. Each input's `space` gives
the required space. Use `acescg` for HDR and `srgb` for SDR, including
**SDR to HDR**, **Matte** and **Erase**. Give masks and guides as `raw`.
For example, use `--space clip=srgb --space mask=raw`
for Erase. A wrong space stops the job before upload.

All 12 clip presets use ComfyUI-LTXVideo and send half-float EXR frames. SDR inputs
hold sRGB values. The loader's `acescct` setting passes them through unchanged.
**SDR to HDR** then converts them to ACEScct in `ImageColorSpace` and
returns linear `acescg` frames.
Use an HDR variant to preserve highlights already present in the source.

## Set up a server

1. Open **ComfyUI → Local server**. Choose a folder with room for the
   software, models and frames. Select the backend and click **Install, resume
   or update**. ComfyUI runs separately and has its own licence. For a portable
   installation, select **Link an existing ComfyUI installation**, find ComfyUI
   and Python, then save and start directly. The add-on keeps its working files
   outside that folder. Only install or reinstall packs if you want to update
   LTXVideo and its Python dependencies there.
2. In **Models**, check sizes and licences. Follow the repository address to
   accept gated licences. If needed, store a Hugging Face read token in the
   system keychain. Download the files for your task. For imported workflows
   without download links, put the files in the indicated model folders.
3. Click **Start server**, then **Targets → Check local server**. Restart the
   server after adding models. A server you already run can use the local port
   directly. Set the port and click **Save settings**.
4. For another machine, add its name and address under **Targets**. Check it
   and explicitly allow sending pictures before running a job there.

## Matte and Erase

Both use the same LTXVideo pack. In **Models**, download the LTX 2.5 distilled
transformer, Gemma 4 text encoder and both the audio and video VAEs.

- **Matte** needs the Alpha Gen LoRA and a clip. An optional guide mask helps
  isolate one object. Matte refines soft edges in tiles on large shots.
- **Erase** needs the LTX 2.3 In-Outpainting LoRA, a clip of up to 400 frames
  and a mask marking the area to fill. Place the returned patch over the clip.

Use the same frame range for a mask and its clip. Both tasks send half-float
EXR frames. Input masks and guides use the first channel (red in RGB or RGBA).
Matte and Alpha Gen read green from the model's output and write that value
to all four channels of the mask.

## Add a preset

Import a trusted ComfyUI API JSON file. Editor JSON also needs a running local
server to read node definitions. The importer finds the first clip loader
(or a single image), named primitive settings and the first frame saver.
For a saved video, connect `SaveVideo` to `CreateVideo` so the add-on can take
the images before encoding. A finished video alone cannot be imported.

**Workflows** shows your folder. Copy a preset there to add settings or edit
its `manifest.toml` and graph files. Use **Rescan** to see errors. Studios can
supply more folders through `GEAR_WORKFLOWS`. Your copy takes precedence.

## Upload limits

Frames upload separately, up to three at a time. ComfyUI normally limits
each upload to 100 MB. **Start server** sets `--max-upload-size 4096`.

Only imported graphs with `LoadVideo` need a single QuickTime file. A test
clip of 121 frames at 1920 × 1080 with simulated film grain took **1,505,688,495
bytes** (1.51 GB) as lossless 16-bit RGB PNG in QuickTime. Size varies with
detail and noise. If the server refuses it, raise `--max-upload-size` and
restart, or replace the video loader with `LTXVLoadEXRSequence` and import
the graph again. For sRGB input, copy a preset's SDR input settings into
your manifest so the add-on sends sRGB values.

## Limits

- You can change only the settings listed by the task. To control
  another graph widget, copy the preset and add the setting to its `manifest.toml`.
- Clip jobs exchange NPY or EXR frames with the host. Imported graphs take and
  return the spaces named by each input and output's `encoding` in
  `manifest.toml`. Jobs carry no audio and do not stream.
- Allow space for uploaded and generated frames. On a local server started
  from the panel, the add-on removes the job folders it creates. On other
  servers or after a crash, remove finished jobs from `input/gear` and
  `output/gear` yourself.
