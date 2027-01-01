# Alpha Gen

Makes a subject matte without a prompt.

The SDR input is a sequence of half-float EXR frames with sRGB values.
LTXVLoadEXRSequence uses `acescct` to pass those values through unchanged.
The result is a matte in 16-bit PNG frames.
