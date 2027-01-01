//! Constant-rate QuickTime. Each frame is one independent PNG sample and chunk.
use super::{
    encode::{encode_png16, fps_fraction, Img},
    manifest::Encoding,
};
use std::io::{self, Seek, SeekFrom, Write};

pub struct Movie<W> {
    file: W,
    samples: Vec<(u64, u32)>,
    size: (u32, u32),
    fps: f32,
    encoding: Encoding,
}

impl<W: Write + Seek> Movie<W> {
    pub fn new(mut file: W, size: (u32, u32), fps: f32, encoding: Encoding) -> io::Result<Self> {
        if size.0 > 65535 || size.1 > 65535 {
            return Err(io::Error::other("QuickTime dimensions exceed 65535"));
        }
        file.write_all(b"\0\0\0\x14ftypqt  \0\0\0\0qt  ")?;
        file.write_all(b"\0\0\0\x01mdat\0\0\0\0\0\0\0\0")?;
        Ok(Self {
            file,
            samples: Vec::new(),
            size,
            fps,
            encoding,
        })
    }
    pub fn frame(&mut self, img: &Img) -> io::Result<()> {
        if (img.w, img.h) != self.size {
            return Err(io::Error::other("Frame dimensions changed"));
        }
        let bytes = encode_png16(img).map_err(io::Error::other)?;
        self.samples
            .push((self.file.stream_position()?, u32::try_from(bytes.len()).map_err(io::Error::other)?));
        self.file.write_all(&bytes)
    }
    pub fn finish(mut self) -> io::Result<W> {
        let end = self.file.stream_position()?;
        self.file.seek(SeekFrom::Start(28))?;
        self.file.write_all(&(end - 20).to_be_bytes())?;
        self.file.seek(SeekFrom::Start(end))?;
        let (scale, step) = fps_fraction(self.fps);
        let mut moov = Atoms::default();
        let (w, h) = self.size;
        let count = self.samples.len() as u32;
        let duration = count as u64 * step as u64;
        let matrix = [65536, 0, 0, 0, 65536, 0, 0, 0, 1 << 30];
        moov.atom(b"moov", |a| {
            a.atom(b"mvhd", |a| {
                a.time(scale as u32, duration);
                a.words(&[65536, 1 << 24, 0, 0]);
                a.words(&matrix);
                a.words(&[0, 0, 0, 0, 0, 0, 2]);
            });
            a.atom(b"trak", |a| {
                a.atom(b"tkhd", |a| {
                    a.words(&[0x01000003, 0, 0, 0, 0, 1, 0]);
                    a.long(duration);
                    a.words(&[0; 4]);
                    a.words(&matrix);
                    a.words(&[w << 16, h << 16]);
                });
                a.atom(b"mdia", |a| {
                    a.atom(b"mdhd", |a| {
                        a.time(scale as u32, duration);
                        a.words(&[0]);
                    });
                    a.atom(b"hdlr", |a| {
                        a.words(&[0]);
                        a.0.extend(b"mhlrvide");
                        a.words(&[0; 3]);
                        a.0.push(0)
                    });
                    a.atom(b"minf", |a| {
                        a.atom(b"vmhd", |a| a.words(&[1, 0, 0]));
                        a.atom(b"hdlr", |a| {
                            a.words(&[0]);
                            a.0.extend(b"dhlralis");
                            a.words(&[0; 3]);
                            a.0.push(0)
                        });
                        a.atom(b"dinf", |a| {
                            a.atom(b"dref", |a| {
                                a.words(&[0, 1]);
                                a.atom(b"alis", |a| a.words(&[1]))
                            })
                        });
                        a.atom(b"stbl", |a| {
                            a.atom(b"stsd", |a| {
                                a.words(&[0, 1]);
                                a.atom(b"png ", |a| {
                                    a.words(&[0, 1, 0, 0, 0, 0, (w << 16) | h, 72 << 16, 72 << 16, 0]);
                                    a.short(1);
                                    a.words(&[0; 8]);
                                    a.short(24);
                                    a.short(0xffff);
                                    a.atom(b"colr", |a| {
                                        a.0.extend(b"nclc");
                                        a.short(1);
                                        a.short(match self.encoding {
                                            Encoding::Srgb => 13,
                                            Encoding::Rec709 => 1,
                                            _ => 8,
                                        });
                                        a.short(1);
                                    });
                                });
                            });
                            a.words_atom(b"stts", &[0, 1, count, step as u32]);
                            a.words_atom(b"stsc", &[0, 1, 1, 1, 1]);
                            a.atom(b"stsz", |a| {
                                a.words(&[0, 0, count]);
                                for &(_, len) in &self.samples {
                                    a.words(&[len])
                                }
                            });
                            a.offsets(&self.samples);
                        });
                    });
                });
            });
        });
        self.file.write_all(&moov.0)?;
        self.file.flush()?;
        Ok(self.file)
    }
}

#[derive(Default)]
struct Atoms(Vec<u8>);
impl Atoms {
    fn atom(&mut self, name: &[u8; 4], body: impl FnOnce(&mut Self)) {
        let start = self.0.len();
        self.words(&[0]);
        self.0.extend(name);
        body(self);
        let len = (self.0.len() - start) as u32;
        self.0[start..start + 4].copy_from_slice(&len.to_be_bytes());
    }
    fn words_atom(&mut self, name: &[u8; 4], words: &[u32]) {
        self.atom(name, |a| a.words(words))
    }
    fn short(&mut self, n: u16) {
        self.0.extend(n.to_be_bytes())
    }
    fn words(&mut self, words: &[u32]) {
        for n in words {
            self.0.extend(n.to_be_bytes())
        }
    }
    fn long(&mut self, n: u64) {
        self.0.extend(n.to_be_bytes())
    }
    fn time(&mut self, scale: u32, duration: u64) {
        self.words(&[1 << 24, 0, 0, 0, 0, scale]);
        self.long(duration)
    }
    fn offsets(&mut self, samples: &[(u64, u32)]) {
        let wide = samples.iter().any(|&(p, _)| p > u32::MAX as u64);
        self.atom(if wide { b"co64" } else { b"stco" }, |a| {
            a.words(&[0, samples.len() as u32]);
            for &(p, _) in samples {
                if wide {
                    a.long(p)
                } else {
                    a.words(&[p as u32])
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn word(b: &[u8], i: usize) -> usize {
        u32::from_be_bytes(b[i..i + 4].try_into().unwrap()) as usize
    }
    #[test]
    fn png_samples() {
        let mut m = Movie::new(io::Cursor::new(Vec::new()), (64, 32), 23.976, Encoding::Srgb).unwrap();

        for i in 0..7 {
            let mut img = Img::solid(64, 32, [1.; 4]);
            for (j, p) in img.rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                for (c, v) in p[..3].iter_mut().enumerate() {
                    let n = (i * 10007 + j * 31 + c * 109) as u16;
                    *v = n as f32 / 65535.;
                }
            }
            m.frame(&img).unwrap();
        }
        let b = m.finish().unwrap().into_inner();
        assert_eq!(&b[24..28], b"mdat");
        let end = 20 + u64::from_be_bytes(b[28..36].try_into().unwrap()) as usize;
        assert_eq!(end + word(&b, end), b.len());
        assert_eq!(&b[end + 4..end + 8], b"moov");
        let find = |id: &[u8; 4]| end + b[end..].windows(4).position(|w| w == id).unwrap() + 4;
        assert_eq!(word(&b, find(b"mdhd") + 20), 24000);
        assert_eq!(word(&b, find(b"stts") + 12), 1001);
        assert_eq!(word(&b, find(b"stsz") + 8), 7);
        assert_eq!(&b[find(b"colr")..find(b"colr") + 10], b"nclc\0\x01\0\x0d\0\x01");
        assert_eq!(word(&b, find(b"png ") + 24), 64 << 16 | 32);
        let mut off = 36;
        for j in 0..7 {
            assert_eq!(word(&b, find(b"stco") + 8 + 4 * j), off);
            assert_eq!(&b[off + 24..off + 26], &[16, 2]);
            off += word(&b, find(b"stsz") + 12 + 4 * j);
        }
        assert_eq!(off, end);
        let mut a = Atoms::default();
        a.offsets(&[(36, 77), (1 << 32, 88)]);
        assert_eq!(&a.0[4..8], b"co64");
        assert_eq!(word(&a.0, 24), 1);
        assert_eq!(word(&a.0, 28), 0);
    }
}
