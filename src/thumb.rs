//! Small previews of images, drawn with half blocks in ordinary colors, so they
//! work in any terminal with 24-bit color.

use std::sync::Arc;

use ratatui::style::{Color, Style};

use crate::text::{Row, Spans};

/// The longest side that is kept, in pixels.
const SIDE: usize = 160;
/// Larger images take too long to read for a preview.
const PIXELS: usize = 60_000_000;

#[derive(Debug)]
pub struct Thumb {
    width: usize,
    pixels: Vec<[u8; 3]>,
}

/// Averages of the pixels that fall on each smaller one.
struct Shrink {
    from: (usize, usize),
    to: (usize, usize),
    sums: Vec<[u32; 4]>,
}

impl Shrink {
    fn new(from: (usize, usize), to: (usize, usize)) -> Self {
        Self { from, to, sums: vec![[0; 4]; to.0 * to.1] }
    }

    fn add(&mut self, x: usize, y: usize, [r, g, b]: [u8; 3]) {
        let at = (y * self.to.1 / self.from.1) * self.to.0 + x * self.to.0 / self.from.0;
        for (sum, n) in self.sums[at].iter_mut().zip([r, g, b, 1]) {
            *sum += u32::from(n);
        }
    }

    /// Read a PNG a row at a time, so a small file can't unpack into a lot of memory.
    fn read(png: &[u8], side: usize) -> Option<Self> {
        let mut decoder = png::Decoder::new_with_limits(std::io::Cursor::new(png), png::Limits { bytes: 16 << 20 });
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder.read_info().ok()?;
        let size = (reader.info().width as usize, reader.info().height as usize);
        if reader.info().interlaced || size.0.checked_mul(size.1).is_none_or(|n| n == 0 || n > PIXELS) {
            return None;
        }
        let samples = reader.output_color_type().0.samples();
        let mut small = Self::new(size, fit(size, (side, side)));
        let mut y = 0;
        while let Some(row) = reader.next_row().ok()? {
            for (x, p) in row.data().chunks_exact(samples).take(size.0).enumerate() {
                small.add(x, y.min(size.1 - 1), if samples < 3 { [p[0]; 3] } else { [p[0], p[1], p[2]] });
            }
            y += 1;
        }
        Some(small)
    }

    fn done(self) -> Thumb {
        let mean = |[r, g, b, n]: [u32; 4]| [r, g, b].map(|c| (c / n.max(1)) as u8);
        Thumb { width: self.to.0, pixels: self.sums.into_iter().map(mean).collect() }
    }
}

/// The size that fits in a box with the same shape. Never larger, never empty.
fn fit((w, h): (usize, usize), (max_w, max_h): (usize, usize)) -> (usize, usize) {
    if w <= max_w && h <= max_h {
        (w, h)
    } else if w * max_h > h * max_w {
        (max_w, (h * max_w / w).max(1))
    } else {
        ((w * max_h / h).max(1), max_h)
    }
}

/// The same picture as a PNG of at most `limit` bytes, no smaller than it needs to be.
pub fn smaller(png: &[u8], limit: usize) -> Option<Vec<u8>> {
    [2400, 1600, 1000].into_iter().find_map(|side| {
        let image = Shrink::read(png, side)?.done();
        let mut out = Vec::new();
        let height = image.pixels.len() / image.width;
        let mut encoder = png::Encoder::new(&mut out, image.width as u32, height as u32);
        encoder.set_color(png::ColorType::Rgb);
        encoder.write_header().ok()?.write_image_data(image.pixels.as_flattened()).ok()?;
        (out.len() <= limit).then_some(out)
    })
}

impl Thumb {
    /// `None` if it can't be shown; the image itself can still be sent.
    pub fn new(png: &[u8]) -> Option<Self> {
        Some(Shrink::read(png, SIDE)?.done())
    }

    /// Rows of at most `cols` columns, two pixels to a character.
    fn rows(&self, cols: usize, rows: usize) -> Vec<Spans> {
        let size = (self.width, self.pixels.len() / self.width);
        let to = fit(size, (cols.max(1), rows.max(1) * 2));
        let mut small = Shrink::new(size, to);
        for (i, p) in self.pixels.iter().enumerate() {
            small.add(i % size.0, i / size.0, *p);
        }
        let color = |[r, g, b]: [u8; 3]| Color::Rgb(r, g, b);
        let lines: Vec<Vec<[u8; 3]>> = small.done().pixels.chunks(to.0).map(<[_]>::to_vec).collect();
        let cell = |top: [u8; 3], below: Option<&[u8; 3]>| {
            let style = Style::new().fg(color(top));
            ("▀".to_owned(), below.map_or(style, |b| style.bg(color(*b))))
        };
        let row = |pair: &[Vec<[u8; 3]>]| {
            pair[0].iter().enumerate().map(|(x, top)| cell(*top, pair.get(1).map(|l| &l[x]))).collect()
        };
        lines.chunks(2).map(row).collect()
    }
}

/// Previews side by side, as many as fit. The rows hold nothing to select or copy.
pub fn strip(thumbs: &[Arc<Thumb>], width: usize, rows: usize) -> Vec<Row> {
    let mut out: Vec<(Spans, usize)> = Vec::new();
    let mut used = 0;
    for thumb in thumbs {
        let next = thumb.rows(width, rows);
        let cols = next.first().map_or(0, Vec::len);
        if used > 0 && used + 1 + cols > width {
            break;
        }
        let start = if used > 0 { used + 1 } else { 0 };
        out.resize(out.len().max(next.len()), Default::default());
        for ((line, filled), cells) in out.iter_mut().zip(next) {
            line.push((" ".repeat(start - *filled), Style::new()));
            line.extend(cells);
            *filled = start + cols;
        }
        used = start + cols;
    }
    out.into_iter().map(|(spans, _)| Row { content: 0..0, ..Row::new(spans) }).collect()
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A PNG whose left half is red and right half blue.
    pub fn sample(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgb);
        let row = (0..width).flat_map(|x| if x < width / 2 { [255, 0, 0] } else { [0, 0, 255] });
        let row: Vec<u8> = row.collect();
        encoder.write_header().unwrap().write_image_data(&row.repeat(height as usize)).unwrap();
        out
    }

    #[test]
    fn a_preview_keeps_the_shape_and_colors() {
        let thumb = Arc::new(Thumb::new(&sample(400, 200)).unwrap());
        assert_eq!((thumb.width, thumb.pixels.len()), (160, 160 * 80));
        let rows = strip(std::slice::from_ref(&thumb), 20, 50);
        assert_eq!((rows.len(), rows[0].spans.len() - 1), (5, 20));
        let ends = [&rows[0].spans[1], rows[0].spans.last().unwrap()].map(|(_, s)| (s.fg, s.bg));
        let (red, blue) = (Some(Color::Rgb(255, 0, 0)), Some(Color::Rgb(0, 0, 255)));
        assert_eq!(ends, [(red, red), (blue, blue)]);
        assert_eq!(rows[0].slice(0..99), "", "nothing to copy");
        assert_eq!(strip(std::slice::from_ref(&thumb), 200, 4).len(), 4);
        // Two that fit, and one that doesn't.
        let row = &strip(&[thumb.clone(), thumb.clone(), thumb], 34, 4)[0];
        assert_eq!(crate::text::spans_width(&row.spans), 33);
    }

    #[test]
    fn a_large_image_is_shrunk_until_it_is_small_enough() {
        // Noise, which hardly compresses.
        let mut n = 1u32;
        let noise: Vec<u8> = std::iter::repeat_with(|| {
            n = n.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (n >> 24) as u8
        })
        .take(1800 * 1200 * 3)
        .collect();
        let mut big = Vec::new();
        let mut encoder = png::Encoder::new(&mut big, 1800, 1200);
        encoder.set_color(png::ColorType::Rgb);
        encoder.write_header().unwrap().write_image_data(&noise).unwrap();
        let small = smaller(&big, 3_750_000).unwrap();
        assert!(big.len() > 3_750_000 && small.len() <= 3_750_000);
        let info = png::Decoder::new(std::io::Cursor::new(&small)).read_info().unwrap().info().size();
        assert_eq!(info, (1000, 666));
        assert!(smaller(&big, 100).is_none() && smaller(b"junk", 100).is_none());
    }

    #[test]
    fn odd_shapes_and_bad_files_are_no_trouble() {
        for (w, h) in [(1, 1), (3, 1), (1, 3), (5000, 1), (1, 5000)] {
            let thumb = Arc::new(Thumb::new(&sample(w, h)).unwrap());
            assert!(!strip(&[thumb], 10, 3).is_empty());
        }
        let good = sample(50, 50);
        assert!(Thumb::new(&good[..good.len() / 2]).is_none() && Thumb::new(b"\x89PNG\r\n\x1a\nrest").is_none());
        // Claims to be far larger than it is.
        let mut bomb = good;
        bomb[16..24].copy_from_slice(&[0x7f, 0xff, 0xff, 0xff, 0x7f, 0xff, 0xff, 0xff]);
        assert!(Thumb::new(&bomb).is_none());
    }
}
