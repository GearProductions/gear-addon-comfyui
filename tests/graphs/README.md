# Still graph fixtures

The JSON files contain the graph under ComfyUI's `prompt` key. The four
`render-zimage.*` and `render-qwen2511.*` fixtures come directly from the
source of `Engine::graph` and `Engine::files` in Gear Render's `gear-viewer`
at commit `64e81b7`. Each uses one picture and two user LoRAs. Turbo and
Draft use Windows file names as returned by the server. Z-Image Turbo uses
the default Freedom of 0.6 and Full uses 0.999. Both Qwen Edit variants use
Render's Anything2Real strength of 0.85. The JSON preserves the f32 values.

For the other fixtures, a temporary Rust program compiled the audited Photo
and Render builders in separate modules.
It called Photo's `Engine::resolve` and `graph_with`, Render's `Engine::graph`
and both copies of `caption_graph` and `moss_enhance_graph`. It supplied neutral
requests and the upload replies `a.png [temp]`, `b.png [temp]`, `c.png [temp]`.
The fake server returns the same names independently of the uploaded names.

Photo uses one reference and alternate files for full Klein and both Qwen
2.1 variants. Render uses three references for Qwen 2.1. The seed is 987654321.
LoRA strengths before rounding are 0.7346 and −1.25 in that order. MOSS
covers the panel defaults, both extremes and the switch at 0.999. The locked
request contains a single target box. The text fixtures keep Photo's CRLF
and Render's LF system prompts. Only node IDs and object key order are
normalised in the comparison.

Klein system prompts from [Black Forest Labs](https://huggingface.co/black-forest-labs/flux-3-image-klein-pup),
copyright Black Forest Labs, [Apache 2.0](https://www.apache.org/licenses/LICENSE-2.0).
The apps' MOSS prompt draws on the [OpenMOSS prompt enhancer](https://github.com/OpenMOSS/MOSS-Image)
(Apache 2.0) and ComfyUI's MOSS text-to-image template.
