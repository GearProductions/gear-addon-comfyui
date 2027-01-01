# Day to Night

Relights daylight footage as a night scene.

The SDR input is a sequence of half-float EXR frames with sRGB values.
LTXVLoadEXRSequence uses `acescct` to pass those values through unchanged.
The SDR graph saves 16-bit PNG frames. The HDR graph takes and returns linear ACEScg EXR frames.
