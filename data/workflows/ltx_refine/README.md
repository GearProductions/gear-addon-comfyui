# Refine

Rebuilds fine detail and texture at Full HD, 4K or 8K.

The SDR input is a sequence of half-float EXR frames with sRGB values.
LTXVLoadEXRSequence uses `acescct` to pass those values through unchanged.
The SDR graph saves 16-bit PNG frames. The HDR graph takes and returns linear ACEScg EXR frames.
