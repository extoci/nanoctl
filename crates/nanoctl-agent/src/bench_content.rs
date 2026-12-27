// Deterministic gaming-realistic synthetic content for codec benchmarks.
//
// Live-capture benchmarks are not reproducible: the scene depends on whatever
// the host desktop happens to show, so codec comparisons across machines or
// runs measure the desktop instead of the encoder. This generator synthesizes
// the encoder-relevant structure of real gameplay in-process with no assets:
//
// - a large composited world (smooth sky gradients, flat-shaded buildings with
//   structured detail, textured terrain) the camera pans across with realistic
//   drift and fast mouse-flick acceleration,
// - independently moving entities, particle bursts and muzzle flashes,
// - sharp high-contrast HUD elements: small text, thin lines, a minimap and
//   animated counters — the hardest content in real streams,
// - scene cuts every few seconds and subtle per-frame grain.
//
// Everything derives from one seed, so a benchmark report can be reproduced
// bit-exactly on any platform.

/// 5x7 bitmap font, one byte per column, bit 0 = top row. Covers the uppercase
/// letters, digits and symbols the HUD strings use; lowercase maps to uppercase.
mod font5x7 {
    pub const WIDTH: usize = 5;

    const fn glyph(bits: [u8; 7]) -> [u8; 7] {
        bits
    }

    // Each glyph is 7 rows of 5 pixels, MSB-left for readability in source.
    pub fn bitmap(ch: u8) -> [u8; 7] {
        match ch {
            b'A' => glyph([
                0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
            ]),
            b'B' => glyph([
                0b11110, 0b10001, 0b11110, 0b10001, 0b10001, 0b10001, 0b11110,
            ]),
            b'C' => glyph([
                0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110,
            ]),
            b'D' => glyph([
                0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110,
            ]),
            b'E' => glyph([
                0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
            ]),
            b'F' => glyph([
                0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000,
            ]),
            b'G' => glyph([
                0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110,
            ]),
            b'H' => glyph([
                0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
            ]),
            b'I' => glyph([
                0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
            ]),
            b'J' => glyph([
                0b00111, 0b00010, 0b00010, 0b00010, 0b00010, 0b10010, 0b01100,
            ]),
            b'K' => glyph([
                0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001,
            ]),
            b'L' => glyph([
                0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
            ]),
            b'M' => glyph([
                0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001,
            ]),
            b'N' => glyph([
                0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001,
            ]),
            b'O' => glyph([
                0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
            ]),
            b'P' => glyph([
                0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000,
            ]),
            b'Q' => glyph([
                0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101,
            ]),
            b'R' => glyph([
                0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
            ]),
            b'S' => glyph([
                0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
            ]),
            b'T' => glyph([
                0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
            ]),
            b'U' => glyph([
                0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
            ]),
            b'V' => glyph([
                0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100,
            ]),
            b'W' => glyph([
                0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001,
            ]),
            b'X' => glyph([
                0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001,
            ]),
            b'Y' => glyph([
                0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100,
            ]),
            b'Z' => glyph([
                0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111,
            ]),
            b'0' => glyph([
                0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
            ]),
            b'1' => glyph([
                0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
            ]),
            b'2' => glyph([
                0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
            ]),
            b'3' => glyph([
                0b11111, 0b00001, 0b00010, 0b00110, 0b00001, 0b10001, 0b01110,
            ]),
            b'4' => glyph([
                0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
            ]),
            b'5' => glyph([
                0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
            ]),
            b'6' => glyph([
                0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
            ]),
            b'7' => glyph([
                0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
            ]),
            b'8' => glyph([
                0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
            ]),
            b'9' => glyph([
                0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
            ]),
            b'-' => glyph([
                0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000,
            ]),
            b'>' => glyph([
                0b01000, 0b00100, 0b00010, 0b00001, 0b00010, 0b00100, 0b01000,
            ]),
            b':' => glyph([
                0b00000, 0b00100, 0b00000, 0b00000, 0b00000, 0b00100, 0b00000,
            ]),
            b'/' => glyph([
                0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000,
            ]),
            b'+' => glyph([
                0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000,
            ]),
            b'.' => glyph([
                0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00110,
            ]),
            b'_' => glyph([
                0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111,
            ]),
            b'=' => glyph([
                0b00000, 0b00000, 0b11111, 0b00000, 0b11111, 0b00000, 0b00000,
            ]),
            _ => glyph([0; 7]),
        }
    }
}

/// Small fast deterministic PRNG (xorshift64*) — content must be bit-exact across platforms.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u32) -> u32 {
        (self.next_u64() % u64::from(n)) as u32
    }

    fn unit(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1u64 << 24) as f32
    }

    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.unit()
    }
}

struct Entity {
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    tint: [i16; 3],
}

struct Particle {
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    life: i32,
}

/// Value-noise octave resampled bilinearly onto the world grid.
struct NoiseField {
    values: Vec<f32>,
    size: usize,
}

fn noise_field(size: usize, seed: u64) -> NoiseField {
    // Weighted multi-octave value noise: large landforms dominate, fine octaves
    // add texture without turning the scene into static.
    const WEIGHTS: [f32; 5] = [6.0, 3.0, 1.2, 0.4, 0.12];
    let mut values = vec![0.0_f32; size * size];
    let mut rng = Rng(seed.wrapping_add(1));
    for (octave, weight) in WEIGHTS.iter().enumerate() {
        let step = 16_usize << octave;
        let gw = size / step + 2;
        let mut grid = vec![0.0_f32; gw * gw];
        for cell in grid.iter_mut() {
            *cell = rng.unit();
        }
        // Adjacent output rows share the same horizontal interpolation.
        // Keep only the two grid rows needed for the current strip.
        let mut top = vec![0.0; size];
        let mut bottom = vec![0.0; size];
        let expand = |row: usize, out: &mut [f32]| {
            let cells = &grid[row * gw..(row + 1) * gw];
            for (chunk, pair) in out.chunks_mut(step).zip(cells.windows(2)) {
                let delta = pair[1] - pair[0];
                for (x, value) in chunk.iter_mut().enumerate() {
                    *value = pair[0] + delta * (x as f32 / step as f32);
                }
            }
        };
        expand(0, &mut top);
        for (row, strip) in values.chunks_mut(step * size).enumerate() {
            expand(row + 1, &mut bottom);
            for (y, line) in strip.chunks_exact_mut(size).enumerate() {
                let fy = y as f32 / step as f32;
                for x in 0..size {
                    line[x] += (top[x] + (bottom[x] - top[x]) * fy) * weight;
                }
            }
            std::mem::swap(&mut top, &mut bottom);
        }
    }
    let (mut lo, mut hi) = (f32::MAX, f32::MIN);
    for &v in &values {
        lo = lo.min(v);
        hi = hi.max(v);
    }
    let span = (hi - lo).max(f32::EPSILON);
    for v in values.iter_mut() {
        *v = (*v - lo) / span;
    }
    NoiseField { values, size }
}

/// One composited world the camera roams. RGBA for direct row copies.
struct World {
    pixels: Vec<u8>,
    size: usize,
}

impl World {
    fn build(size: usize, seed: u64) -> Self {
        let mut rng = Rng(seed.wrapping_add(7));
        let mut pixels = vec![0_u8; size * size * 4];
        let sky_h = size * 22 / 100;
        // Sky: smooth vertical gradient with slight horizontal variation.
        for y in 0..sky_h {
            let t = y as f32 / sky_h as f32;
            for x in 0..size {
                let sx = x as f32 / size as f32;
                let i = (y * size + x) * 4;
                pixels[i] = ((0.35 + 0.25 * t + 0.05 * (sx * 6.0).sin()) * 255.0) as u8;
                pixels[i + 1] = ((0.55 + 0.20 * t) * 255.0) as u8;
                pixels[i + 2] = ((0.85 - 0.15 * t) * 255.0) as u8;
                pixels[i + 3] = 255;
            }
        }
        // Clouds: smooth bright ellipses.
        for _ in 0..24 {
            let cx = rng.below(size as u32) as f32;
            let cy = rng.below(sky_h as u32) as f32;
            let rw = rng.range(120.0, 400.0);
            let rh = rng.range(20.0, 60.0);
            let reach = rw.ceil() as i64 + 4;
            let x0 = (cx as i64 - reach).max(0);
            let x1 = (cx as i64 + reach).min(size as i64 - 1);
            let y0 = (cy as i64 - rh.ceil() as i64 - 4).max(0);
            let y1 = (cy as i64 + rh.ceil() as i64 + 4).min(sky_h as i64 - 1);
            for y in y0..=y1 {
                for x in x0..=x1 {
                    let dx = (x as f32 - cx) / rw;
                    let dy = (y as f32 - cy) / rh;
                    let d = dx * dx + dy * dy;
                    let boost = (-d * 4.0).exp() * 0.5 * 255.0;
                    if boost > 1.0 {
                        let i = (y as usize * size + x as usize) * 4;
                        for c in 0..3 {
                            let v = pixels[i + c] as f32 + boost;
                            pixels[i + c] = v.min(255.0) as u8;
                        }
                    }
                }
            }
        }
        // Terrain: cel-quantized noise mountains with crisp band edges and fine grain.
        let noise = noise_field(size, seed.wrapping_add(11));
        let mut fine = Rng(seed.wrapping_add(13));
        for y in sky_h..size {
            for x in 0..size {
                let n = noise.values[y * noise.size.min(size) + x.min(noise.size - 1)];
                let levels = 6.0_f32;
                let q = (n * levels).floor() / levels + 0.2 * ((n * levels).fract()) / levels;
                let grain = (fine.unit() - 0.5) * 0.06 * 255.0;
                let i = (y * size + x) * 4;
                pixels[i] = ((q * 0.9 + 0.05) * 255.0 + grain).clamp(0.0, 255.0) as u8;
                pixels[i + 1] = ((q * 0.85 + 0.12) * 255.0 + grain).clamp(0.0, 255.0) as u8;
                pixels[i + 2] = ((q * 0.55) * 0.8 * 255.0 + grain).clamp(0.0, 255.0) as u8;
                pixels[i + 3] = 255;
            }
        }
        // Terrain band edges: darken quantization boundaries into crisp outlines.
        for y in (sky_h + 1)..size {
            for x in 1..size {
                let here = noise.values[y * noise.size + x];
                let left = noise.values[y * noise.size + (x - 1)];
                let up = noise.values[(y - 1) * noise.size + x];
                let band = |v: f32| (v * 6.0).floor();
                if band(here) != band(left) || band(here) != band(up) {
                    let i = (y * size + x) * 4;
                    for c in 0..3 {
                        pixels[i + c] = (pixels[i + c] as f32 * 0.5) as u8;
                    }
                }
            }
        }
        // Buildings: large flat-shaded rectangles with structured window grids.
        for _ in 0..64 {
            let bw = rng.range(120.0, 480.0) as usize;
            let bh = rng.range(150.0, 700.0) as usize;
            if bw >= size || bh >= size {
                continue;
            }
            let bx = rng.below((size - bw) as u32) as usize;
            let max_by = size.saturating_sub(bh).saturating_sub(sky_h / 2).max(1);
            let by = sky_h / 2 + rng.below(max_by as u32) as usize;
            if by + bh > size {
                continue;
            }
            let base = [
                rng.range(0.15, 0.40),
                rng.range(0.15, 0.40),
                rng.range(0.15, 0.40),
            ];
            let rows = (bh / 24).max(1);
            let cols = (bw / 24).max(1);
            let mut window_lit = vec![false; rows * cols];
            for lit in window_lit.iter_mut() {
                *lit = rng.unit() > 0.5;
            }
            for y in 0..bh {
                let shade = 1.0 - 0.25 * (y as f32 / bh as f32);
                let row = (y * rows / bh).min(rows - 1);
                for x in 0..bw {
                    let col = (x * cols / bw).min(cols - 1);
                    let win = if window_lit[row * cols + col] {
                        0.14
                    } else {
                        -0.14
                    };
                    let i = ((by + y) * size + bx + x) * 4;
                    for c in 0..3 {
                        pixels[i + c] = ((base[c] * shade + win) * 255.0).clamp(0.0, 255.0) as u8;
                    }
                    pixels[i + 3] = 255;
                }
            }
            // Crisp dark outline.
            for x in 0..bw {
                for yy in [by, (by + bh - 1).min(size - 1)] {
                    let i = (yy * size + bx + x) * 4;
                    pixels[i] = 5;
                    pixels[i + 1] = 5;
                    pixels[i + 2] = 5;
                }
            }
            for y in 0..bh.min(size - by) {
                for xx in [bx, (bx + bw - 1).min(size - 1)] {
                    let i = ((by + y) * size + xx) * 4;
                    pixels[i] = 5;
                    pixels[i + 1] = 5;
                    pixels[i + 2] = 5;
                }
            }
        }
        // Foliage detail patches: dense texture in select regions.
        for _ in range(48) {
            let fw = rng.range(80.0, 240.0) as usize;
            let fh = rng.range(60.0, 200.0) as usize;
            if fw >= size || fh >= size || sky_h + fh >= size {
                continue;
            }
            let fx = rng.below((size - fw) as u32) as usize;
            let fy = sky_h + rng.below((size - fh - sky_h) as u32) as usize;
            for y in 0..fh {
                for x in 0..fw {
                    let detail = rng.unit() * 0.5;
                    let i = ((fy + y) * size + fx + x) * 4;
                    let keep = 0.3_f32;
                    let r = pixels[i] as f32 / 255.0 * keep + detail * 0.4 * 0.7;
                    let g = pixels[i + 1] as f32 / 255.0 * keep + (detail * 0.9 + 0.1) * 0.7;
                    let b = pixels[i + 2] as f32 / 255.0 * keep + detail * 0.35 * 0.7;
                    pixels[i] = (r * 255.0).min(255.0) as u8;
                    pixels[i + 1] = (g * 255.0).min(255.0) as u8;
                    pixels[i + 2] = (b * 255.0).min(255.0) as u8;
                }
            }
        }
        Self { pixels, size }
    }
}

fn range(n: usize) -> std::ops::Range<usize> {
    0..n
}

/// Selects the synthetic content family for a bench run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SceneKind {
    Gaming,
    TextScroll,
}

impl SceneKind {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "gaming" => Some(Self::Gaming),
            "text" | "text-scroll" => Some(Self::TextScroll),
            _ => None,
        }
    }
}

/// Owning dispatch over the scene generators so `run_bench` stays
/// generator-agnostic.
pub enum BenchScene {
    Gaming(GamingScene),
    TextScroll(TextScrollScene),
}

impl BenchScene {
    pub fn new(kind: SceneKind, width: usize, height: usize, seed: u64) -> Self {
        match kind {
            SceneKind::Gaming => Self::Gaming(GamingScene::new(width, height, seed)),
            SceneKind::TextScroll => Self::TextScroll(TextScrollScene::new(width, height, seed)),
        }
    }

    pub fn next_frame(&mut self) -> &[u8] {
        match self {
            Self::Gaming(scene) => scene.next_frame(),
            Self::TextScroll(scene) => scene.next_frame(),
        }
    }
}

/// Scrolling editor with sharp edges, local typing and periodic theme changes.
pub struct TextScrollScene {
    width: usize,
    height: usize,
    rng: Rng,
    frame: Vec<u8>,
    index: u64,
    scroll: f32,
    scroll_v: f32,
    mouse_x: f32,
    mouse_y: f32,
}

const TEXT_LINE_HEIGHT: usize = 16;
const TEXT_CHAR_WIDTH: usize = 12;

impl TextScrollScene {
    pub fn new(width: usize, height: usize, seed: u64) -> Self {
        Self {
            width,
            height,
            rng: Rng(seed.wrapping_add(77)),
            frame: vec![255_u8; width * height * 4],
            index: 0,
            scroll: 0.0,
            scroll_v: 1.4,
            mouse_x: width as f32 * 0.6,
            mouse_y: height as f32 * 0.4,
        }
    }

    fn put_pixel(&mut self, x: usize, y: usize, rgb: [u8; 3]) {
        if x < self.width && y < self.height {
            let i = (y * self.width + x) * 4;
            self.frame[i] = rgb[0];
            self.frame[i + 1] = rgb[1];
            self.frame[i + 2] = rgb[2];
        }
    }

    fn fill_rect(&mut self, x0: usize, y0: usize, w: usize, h: usize, rgb: [u8; 3]) {
        for y in y0..(y0 + h).min(self.height) {
            for x in x0..(x0 + w).min(self.width) {
                self.put_pixel(x, y, rgb);
            }
        }
    }

    fn draw_glyph(&mut self, x0: usize, y0: usize, ch: u8, scale: usize, rgb: [u8; 3]) {
        let glyph = font5x7::bitmap(ch.to_ascii_uppercase());
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..font5x7::WIDTH {
                if bits & (0b10000 >> col) != 0 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            self.put_pixel(x0 + col * scale + sx, y0 + row * scale + sy, rgb);
                        }
                    }
                }
            }
        }
    }

    /// Deterministic pseudo-code line for a given line index: regenerating
    /// from the index means scrolling never stores the document.
    fn line_chars(line: u64) -> ([u8; 96], usize, [u8; 3]) {
        let mut rng = Rng(line.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(5));
        let mut buf = [b' '; 96];
        let words: &[&[u8]] = &[
            b"fn", b"let", b"mut", b"self", b"frame", b"encode", b"bitrate", b"packet", b"stream",
            b"return", b"match", b"impl", b"pub", b"struct", b"encoder", b"decode", b"latency",
            b"buffer", b"socket", b"result", b"codec", b"width",
        ];
        let indent = (rng.next_u64() % 4) as usize;
        let mut pos = indent * 4;
        let len = 30 + (rng.next_u64() % 50) as usize;
        while pos < len.min(90) {
            let word = words[(rng.next_u64() as usize) % words.len()];
            for b in word {
                if pos < 94 {
                    buf[pos] = *b;
                    pos += 1;
                }
            }
            pos += 1;
            if rng.unit() < 0.25 {
                buf[pos.min(95)] = b'(';
                pos += 1;
            }
        }
        let palette: [[u8; 3]; 5] = [
            [197, 200, 214],
            [150, 120, 220],
            [130, 200, 140],
            [210, 160, 100],
            [110, 115, 130],
        ];
        let color = palette[(line as usize + indent) % palette.len()];
        (buf, len.min(96), color)
    }

    pub fn next_frame(&mut self) -> &[u8] {
        // Light/dark theme cut every 240 frames, the desktop-scrolling
        // analogue of the gaming scene cut: encoders must absorb a full-frame
        // content change without smearing the text that survives it.
        let dark = (self.index as usize / 240).is_multiple_of(2);
        let (bg, gutter_bg) = if dark {
            ([24_u8, 24, 32], [18_u8, 18, 26])
        } else {
            ([240_u8, 240, 236], [225_u8, 224, 220])
        };
        // Invert text brightness on the light theme.
        let brightness_flip = !dark;

        self.scroll += self.scroll_v;
        // Scroll bursts: every ~90 frames the user flicks the wheel.
        if self.index % 90 == 45 {
            self.scroll_v = self.rng.range(6.0, 14.0);
        }
        self.scroll_v = (self.scroll_v * 0.94).max(1.4);
        self.mouse_x += self.rng.range(-3.0, 3.0);
        self.mouse_y += self.rng.range(-2.0, 2.0);
        self.mouse_x = self
            .mouse_x
            .clamp(0.0, self.width.saturating_sub(20) as f32);
        self.mouse_y = self
            .mouse_y
            .clamp(0.0, self.height.saturating_sub(20) as f32);

        self.fill_rect(0, 0, self.width, self.height, bg);
        self.fill_rect(0, 0, 64, self.height, gutter_bg);

        let scroll_px = self.scroll as usize;
        let first_line = scroll_px / TEXT_LINE_HEIGHT;
        let row_offset = scroll_px % TEXT_LINE_HEIGHT;
        let visible = self.height / TEXT_LINE_HEIGHT + 2;
        let scale = 2_usize;
        // Typing target: a line mid-screen whose tail characters appear over
        // time, the localized-update pattern of live editing.
        let typing_line = first_line + visible / 2;
        let typing_chars = ((self.index as usize) / 2) % 40;

        for row in 0..visible {
            let line_index = first_line + row;
            let y = row * TEXT_LINE_HEIGHT;
            if y < row_offset {
                continue;
            }
            let y = y - row_offset;
            if y + TEXT_LINE_HEIGHT > self.height {
                break;
            }
            let (chars, len, mut color) = Self::line_chars(line_index as u64);
            if brightness_flip {
                color = [
                    (255u16 - color[0] as u16) as u8 / 2,
                    (255u16 - color[1] as u16) as u8 / 2,
                    (255u16 - color[2] as u16) as u8 / 2,
                ];
            }
            // Line-number gutter digits.
            let mut num = line_index % 1000;
            for digit in 0..3 {
                let d = b'0' + (num % 10) as u8;
                num /= 10;
                self.draw_glyph(
                    44 - digit * 12,
                    y + 1,
                    d,
                    scale,
                    if dark { [90, 92, 110] } else { [150, 148, 140] },
                );
            }
            let mut visible_len = len;
            if line_index == typing_line {
                visible_len = len.min(30 + typing_chars);
            }
            for (n, ch) in chars.iter().enumerate().take(visible_len) {
                let x = 72 + n * TEXT_CHAR_WIDTH;
                if x + TEXT_CHAR_WIDTH > self.width {
                    break;
                }
                self.draw_glyph(x, y + 1, *ch, scale, color);
            }
            // Blinking block cursor at the typing point.
            if line_index == typing_line && (self.index / 15).is_multiple_of(2) {
                let cx = 72 + visible_len * TEXT_CHAR_WIDTH;
                let cursor = if dark {
                    [220_u8, 220, 230]
                } else {
                    [40_u8, 40, 50]
                };
                self.fill_rect(cx, y + 1, TEXT_CHAR_WIDTH - 2, 13, cursor);
            }
        }

        // Mouse pointer: small white arrow with dark edge drifting in a small
        // area, the classic tiny-moving-element torture case for inter coding.
        let (mx, my) = (self.mouse_x as usize, self.mouse_y as usize);
        for row in 0..14_usize {
            for col in 0..=(row * 2 / 3) {
                let edge = col == 0 || col == row * 2 / 3 || row > 11;
                self.put_pixel(
                    mx + col,
                    my + row,
                    if edge { [20, 20, 20] } else { [245, 245, 245] },
                );
            }
        }

        self.index += 1;
        &self.frame
    }
}

pub struct GamingScene {
    width: usize,
    height: usize,
    worlds: [World; 2],
    rng: Rng,
    cam_x: f32,
    cam_y: f32,
    vx: f32,
    vy: f32,
    entities: Vec<Entity>,
    particles: Vec<Particle>,
    flash: u32,
    flash_xy: (usize, usize),
    frame: Vec<u8>,
    index: u64,
    noise_frames: Vec<Vec<i8>>,
}

impl GamingScene {
    /// Builds the generator. `width`/`height` are the output frame dimensions;
    /// the world is larger so the camera has room to roam.
    pub fn new(width: usize, height: usize, seed: u64) -> Self {
        let world_size = (width.max(height) * 2).max(2048);
        let worlds = [
            World::build(world_size, seed),
            World::build(world_size, seed.wrapping_add(999)),
        ];
        let mut rng = Rng(seed.wrapping_add(3));
        let entities = (0..24)
            .map(|_| Entity {
                x: rng.range(0.0, width as f32 - 40.0),
                y: rng.range(0.0, height as f32 - 40.0),
                vx: rng.range(-9.0, 9.0),
                vy: rng.range(-7.0, 7.0),
                tint: [
                    (rng.unit() * 120.0) as i16 - 60,
                    (rng.unit() * 110.0) as i16 - 30,
                    (rng.unit() * 120.0) as i16 - 60,
                ],
            })
            .collect();
        // Pre-baked grain plates: cycling eight plates keeps film grain without
        // paying per-pixel PRNG cost in the frame loop.
        let mut noise_rng = Rng(seed.wrapping_add(21));
        let noise_frames = (0..8)
            .map(|_| {
                (0..width * height)
                    .map(|_| (noise_rng.next_u64() % 9) as i8 - 4)
                    .collect()
            })
            .collect();
        Self {
            width,
            height,
            worlds,
            rng,
            cam_x: 100.0,
            cam_y: world_size as f32 * 0.35,
            vx: 14.0,
            vy: 5.0,
            entities,
            particles: Vec::new(),
            flash: 0,
            flash_xy: (0, 0),
            frame: vec![0_u8; width * height * 4],
            index: 0,
            noise_frames,
        }
    }

    fn put_pixel(&mut self, x: usize, y: usize, rgb: [u8; 3]) {
        if x < self.width && y < self.height {
            let i = (y * self.width + x) * 4;
            self.frame[i] = rgb[0];
            self.frame[i + 1] = rgb[1];
            self.frame[i + 2] = rgb[2];
        }
    }

    fn draw_text(&mut self, x0: usize, y0: usize, text: &str, scale: usize, rgb: [u8; 3]) {
        for (n, ch) in text.bytes().enumerate() {
            let glyph = font5x7::bitmap(ch.to_ascii_uppercase());
            for (row, bits) in glyph.iter().enumerate() {
                for col in 0..font5x7::WIDTH {
                    if bits & (0b10000 >> col) != 0 {
                        for sy in 0..scale {
                            for sx in 0..scale {
                                self.put_pixel(
                                    x0 + n * (font5x7::WIDTH + 1) * scale + col * scale + sx,
                                    y0 + row * scale + sy,
                                    rgb,
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// Renders the next frame into the internal buffer. Cycling camera pan,
    /// entity and particle motion, HUD animation and scene cuts all advance.
    pub fn next_frame(&mut self) -> &[u8] {
        let world = &self.worlds[(self.index as usize / 240) % 2];
        // Camera: smooth drift with occasional fast mouse-flick acceleration.
        self.cam_x += self.vx;
        self.cam_y += self.vy;
        self.vx *= 0.995;
        self.vy *= 0.995;
        if self.rng.unit() < 0.012 {
            self.vx += self.rng.range(-90.0, 90.0);
            self.vy += self.rng.range(-50.0, 50.0);
        }
        let ws = world.size;
        self.cam_x = self.cam_x.rem_euclid(ws as f32);
        // Roam the terrain-heavy band: the horizon sits in the top third of
        // most frames the way it does in real first-person games, instead of
        // dwelling in featureless sky.
        let sky_h = ws as f32 * 0.22;
        let lo = (sky_h - self.height as f32 * 0.35).max(0.0);
        let hi = (ws - self.height - 1) as f32;
        if self.cam_y < lo {
            self.cam_y = lo;
            self.vy = self.vy.abs();
        }
        if self.cam_y > hi {
            self.cam_y = hi;
            self.vy = -self.vy.abs();
        }
        let cx = self.cam_x as usize;
        let cy = self.cam_y as usize;
        // Copy the camera crop with horizontal wraparound; rows are the unit.
        for row in 0..self.height {
            let src = (cy + row) * ws * 4 + cx * 4;
            let dst = row * self.width * 4;
            if cx + self.width <= ws {
                self.frame[dst..dst + self.width * 4]
                    .copy_from_slice(&world.pixels[src..src + self.width * 4]);
            } else {
                let first = (ws - cx) * 4;
                self.frame[dst..dst + first].copy_from_slice(&world.pixels[src..src + first]);
                let rest = self.width * 4 - first;
                let src2 = (cy + row) * ws * 4;
                self.frame[dst + first..dst + first + rest]
                    .copy_from_slice(&world.pixels[src2..src2 + rest]);
            }
        }
        // Entities: tinted moving blocks.
        for ent in self.entities.iter_mut() {
            ent.x += ent.vx;
            ent.y += ent.vy;
            if ent.x < 0.0 || ent.x > self.width as f32 - 40.0 {
                ent.vx = -ent.vx;
            }
            if ent.y < 0.0 || ent.y > self.height as f32 - 40.0 {
                ent.vy = -ent.vy;
            }
            let ex = ent.x as usize;
            let ey = ent.y as usize;
            for y in ey..(ey + 40).min(self.height) {
                for x in ex..(ex + 40).min(self.width) {
                    let i = (y * self.width + x) * 4;
                    for c in 0..3 {
                        let v = self.frame[i + c] as i16 + ent.tint[c];
                        self.frame[i + c] = (v / 2).clamp(0, 255) as u8;
                    }
                }
            }
        }
        // Particle bursts with a brief muzzle flash.
        if self.rng.unit() < 0.06 {
            let bx =
                self.rng
                    .below((self.width as u32).saturating_sub(400).max(1)) as usize
                    + 200.min(self.width / 2);
            let by = self
                .rng
                .below((self.height as u32).saturating_sub(400).max(1))
                as usize
                + 200.min(self.height / 2);
            for _ in 0..80 {
                let ang = self.rng.range(0.0, std::f32::consts::TAU);
                let spd = self.rng.range(3.0, 22.0);
                self.particles.push(Particle {
                    x: bx as f32,
                    y: by as f32,
                    vx: ang.cos() * spd,
                    vy: ang.sin() * spd,
                    life: self.rng.below(28) as i32 + 12,
                });
            }
            self.flash = 4;
            self.flash_xy = (bx, by);
        }
        let mut alive = Vec::with_capacity(self.particles.len());
        let particles: Vec<Particle> = self.particles.drain(..).collect();
        let mut dots = Vec::new();
        for mut p in particles {
            p.x += p.vx;
            p.y += p.vy;
            p.life -= 1;
            if p.life > 0
                && p.x >= 0.0
                && p.x < self.width as f32
                && p.y >= 0.0
                && p.y < self.height as f32
            {
                let bright = (130 + p.life * 6).min(255) as u8;
                dots.push((p.x as usize, p.y as usize, bright));
                alive.push(p);
            }
        }
        for (px, py, bright) in dots {
            for dy in 0..3_usize {
                for dx in 0..3_usize {
                    self.put_pixel(
                        px.saturating_sub(1) + dx,
                        py.saturating_sub(1) + dy,
                        [bright, (u16::from(bright) * 3 / 4) as u8, bright / 3],
                    );
                }
            }
        }
        self.particles = alive;
        self.particles.truncate(600);
        if self.flash > 0 {
            let (bx, by) = self.flash_xy;
            let r = 60 + self.flash as usize * 20;
            let x0 = bx.saturating_sub(r);
            let x1 = (bx + r).min(self.width);
            let y0 = by.saturating_sub(r);
            let y1 = (by + r).min(self.height);
            for y in y0..y1 {
                for x in x0..x1 {
                    let i = (y * self.width + x) * 4;
                    for c in 0..3 {
                        let v = self.frame[i + c] as u16 + 70;
                        self.frame[i + c] = v.min(255) as u8;
                    }
                }
            }
            self.flash -= 1;
        }
        // HUD: crosshair.
        let ccx = self.width / 2;
        let ccy = self.height / 2;
        for d in 0..12_usize {
            for (x, y) in [
                (ccx + d, ccy),
                (ccx.saturating_sub(d), ccy),
                (ccx, ccy + d),
                (ccx, ccy.saturating_sub(d)),
            ] {
                self.put_pixel(x, y, [80, 255, 80]);
                self.put_pixel(x, y + 1, [80, 255, 80]);
                self.put_pixel(x + 1, y, [80, 255, 80]);
            }
        }
        // HUD: health bar bottom-left, slowly draining and recovering.
        let hp = 0.35 + 0.6 * (0.5 + 0.5 * (self.index as f32 / 42.0).sin());
        let bar_y = self.height.saturating_sub(60);
        let bar_x = 40;
        let bar_w = 300;
        let bar_h = 18;
        for y in bar_y..bar_y + bar_h {
            for x in bar_x..bar_x + bar_w {
                self.put_pixel(x, y, [30, 30, 30]);
            }
        }
        let fill = (bar_w as f32 * hp) as usize;
        let hp_rgb = [
            (255.0 * (1.0 - hp) + 30.0) as u8,
            (200.0 * hp + 20.0) as u8,
            40,
        ];
        for y in bar_y + 2..bar_y + bar_h - 2 {
            for x in bar_x + 2..bar_x + fill.max(2) {
                self.put_pixel(x, y, hp_rgb);
            }
        }
        for x in bar_x.saturating_sub(1)..bar_x + bar_w + 1 {
            self.put_pixel(x, bar_y.saturating_sub(1), [255, 255, 255]);
        }
        // HUD: animated ammo counter bottom-right — small sharp changing text.
        let ammo = self.index / 7 % 100;
        let text = format!("{ammo:02} / {:02}", 100 - ammo as u32);
        let scale = 3;
        let tx = self.width.saturating_sub(200);
        let ty = self.height.saturating_sub(70);
        // Dark plate behind text for contrast edges.
        for y in ty.saturating_sub(4)..ty + 7 * scale + 8 {
            for x in tx.saturating_sub(4)..tx + text.len() * 6 * scale + 4 {
                self.put_pixel(x, y, [10, 10, 10]);
            }
        }
        self.draw_text(tx, ty, &text, scale, [255, 255, 255]);
        // HUD: killfeed top-right — dense small text lines.
        let feed = [
            "XX SNIPER XX -> HEADSHOT -> NOOB42",
            "CPT PRICE KILLED RUNNER99",
            "ALPHA1: RUSH B RUSH B",
            "M4A1 +30XP  STREAK X5",
            "PLAYER4321 CONNECTED",
            "ZONE CLOSING IN 12S",
            "HEADSHOT +100",
        ];
        let fx = self.width.saturating_sub(620);
        let fy = 20;
        for (line, row) in feed.iter().enumerate() {
            self.draw_text(fx, fy + line * 24, row, 2, [240, 240, 240]);
        }
        // HUD: minimap top-left with moving enemy dots.
        let mm = 140;
        for y in 20..(20 + mm).min(self.height) {
            for x in 20..(20 + mm).min(self.width) {
                let i = (y * self.width + x) * 4;
                for c in 0..3 {
                    self.frame[i + c] = (self.frame[i + c] as u16 * 2 / 3 + 20) as u8;
                }
            }
        }
        for d in 0..mm {
            self.put_pixel(20 + d, 20, [255, 255, 255]);
            self.put_pixel(20 + d, 20 + mm - 1, [255, 255, 255]);
            self.put_pixel(20, 20 + d, [255, 255, 255]);
            self.put_pixel(20 + mm - 1, 20 + d, [255, 255, 255]);
        }
        let mm_positions: Vec<(usize, usize)> = self
            .entities
            .iter()
            .take(8)
            .map(|ent| {
                (
                    20 + (ent.x / self.width as f32 * mm as f32) as usize,
                    20 + (ent.y / self.height as f32 * mm as f32) as usize,
                )
            })
            .collect();
        for (mx, my) in mm_positions {
            for dy in 0..3_usize {
                for dx in 0..3_usize {
                    self.put_pixel(mx + dx, my + dy, [255, 60, 60]);
                }
            }
        }
        // Film grain: cycle pre-baked plates so the noise changes every frame.
        let plate = &self.noise_frames[(self.index as usize) % 8];
        for (i, px) in self.frame.chunks_exact_mut(4).enumerate() {
            let n = plate[i] as i16;
            for channel in px.iter_mut().take(3) {
                let v = *channel as i16 + n;
                *channel = v.clamp(0, 255) as u8;
            }
        }
        self.index += 1;
        &self.frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scene_generation_is_deterministic() {
        let mut a = GamingScene::new(320, 180, 1);
        let mut b = GamingScene::new(320, 180, 1);
        for _ in 0..10 {
            assert_eq!(a.next_frame(), b.next_frame());
        }
    }

    #[test]
    fn consecutive_frames_move_but_keep_structure() {
        let mut scene = GamingScene::new(320, 180, 1);
        let first = scene.next_frame().to_vec();
        let second = scene.next_frame().to_vec();
        assert_ne!(first, second);
        let changed = first
            .chunks_exact(4)
            .zip(second.chunks_exact(4))
            .filter(|(a, b)| a != b)
            .count();
        // Camera pan moves most of the frame; static HUD must not dominate.
        let total = 320 * 180;
        assert!(changed > total / 4, "too little motion: {changed}/{total}");
        assert!(changed < total, "whole frame flickered: {changed}/{total}");
    }

    #[test]
    fn text_scene_keeps_small_source_frames_opaque() {
        let mut scene = TextScrollScene::new(16, 16, 1);
        for _ in 0..241 {
            let frame = scene.next_frame();
            assert_eq!(frame.len(), 16 * 16 * 4);
            assert!(frame.chunks_exact(4).all(|pixel| pixel[3] == 255));
        }
    }

    #[test]
    fn text_scene_is_deterministic() {
        let mut a = TextScrollScene::new(320, 180, 1);
        let mut b = TextScrollScene::new(320, 180, 1);
        for _ in 0..10 {
            assert_eq!(a.next_frame(), b.next_frame());
        }
    }

    #[test]
    fn text_scene_scrolls_but_keeps_structure() {
        let mut scene = TextScrollScene::new(320, 180, 1);
        let first = scene.next_frame().to_vec();
        let second = scene.next_frame().to_vec();
        assert_ne!(first, second);
        let changed = first
            .chunks_exact(4)
            .zip(second.chunks_exact(4))
            .filter(|(a, b)| a != b)
            .count();
        let total = 320 * 180;
        // Scrolling moves text rows but large areas stay stable between frames.
        assert!(changed > total / 20, "too little motion: {changed}/{total}");
        assert!(changed < total, "whole frame flickered: {changed}/{total}");
    }

    #[test]
    #[ignore = "writes a visual verification frame to /tmp/bench_frame.rgba"]
    fn dump_visual_frame() {
        let mut scene = GamingScene::new(1920, 1080, 1);
        for _ in 0..300 {
            scene.next_frame();
        }
        std::fs::write("/tmp/bench_frame.rgba", scene.next_frame()).unwrap();
    }

    #[test]
    fn glyphs_are_legible_shapes() {
        // Every letter and digit used by the HUD renders at least a handful of pixels.
        for ch in b'A'..=b'Z' {
            let bits: u32 = font5x7::bitmap(ch).iter().map(|row| row.count_ones()).sum();
            assert!(bits >= 5, "glyph {ch} is too sparse: {bits}");
        }
        for ch in b'0'..=b'9' {
            let bits: u32 = font5x7::bitmap(ch).iter().map(|row| row.count_ones()).sum();
            assert!(bits >= 5, "digit {ch} is too sparse: {bits}");
        }
    }
}
