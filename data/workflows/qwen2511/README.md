# Qwen Image Edit 2511

Supply one picture and an edit instruction. Both variants sample from noise
at the input size and use the encoded picture as a reference. Prepare both
dimensions as multiples of 16 to match Render.

User LoRAs from `qwen_image_edit/` load before Anything2Real (strength 0.85
by default). Draft adds Lightning for 4 steps. Full uses 40 steps.
