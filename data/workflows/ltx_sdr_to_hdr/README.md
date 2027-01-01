# SDR to HDR

Expands SDR to HDR with optional 4K or 8K upscaling.

The SDR input is a sequence of half-float EXR frames with sRGB values.
LTXVLoadEXRSequence uses `acescct` to pass those values through unchanged.
ImageColorSpace converts sRGB to ACEScct. The graph saves linear ACEScg EXR frames.
