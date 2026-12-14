#![allow(dead_code)]
mod bench_content;
mod nv12;
mod parent;
mod pixel_format;

use bench_content::{BenchScene, SceneKind};
use pixel_format::PixelFormat;

fn main() {
    for (w, h) in [(1920usize, 1080usize), (2562, 1442), (3840, 2160)] {
        let pitch = w.next_multiple_of(256);
        let size = pitch * h * 3 / 2;
        let mut buffers = [vec![127; size], vec![127; size]];
        for kind in [SceneKind::Gaming, SceneKind::TextScroll] {
            for seed in [1, 42] {
                let mut scene = BenchScene::new(kind, w, h, seed);
                let mut times = [vec![], vec![]];
                let mut changed = 0usize;
                let mut sum = [0.0; 2];
                let mut peak = 0;
                for frame in 0..32 {
                    let mut input = scene.next_frame().to_vec();
                    let format = if frame % 2 == 0 {
                        PixelFormat::Rgba
                    } else {
                        for pixel in input.chunks_exact_mut(4) {
                            pixel.swap(0, 2);
                        }
                        PixelFormat::Bgra
                    };
                    for index in [frame / 2 % 2, 1 - frame / 2 % 2] {
                        let start = std::time::Instant::now();
                        [parent::pixels_to_nv12_strided, nv12::pixels_to_nv12_strided][index](
                            &input,
                            w as u32,
                            h as u32,
                            format,
                            &mut buffers[index],
                            pitch,
                        )
                        .unwrap();
                        times[index].push(start.elapsed().as_micros());
                    }
                    for (row, (a, b)) in buffers[0]
                        .chunks_exact(pitch)
                        .zip(buffers[1].chunks_exact(pitch))
                        .enumerate()
                    {
                        assert!(a[w..].iter().chain(&b[w..]).all(|v| *v == 127));
                        for x in 0..w {
                            peak = peak.max(a[x].abs_diff(b[x]));
                            if row >= h {
                                continue;
                            }
                            let offset = (row * w + x) * 4;
                            let r = if frame % 2 == 0 { 0 } else { 2 };
                            let correct = 16.0
                                + 219.0
                                    * (0.299 * input[offset + r] as f64
                                        + 0.587 * input[offset + 1] as f64
                                        + 0.114 * input[offset + 2 - r] as f64)
                                    / 255.0;
                            sum[0] += (a[x] as f64 - correct).powi(2);
                            sum[1] += (b[x] as f64 - correct).powi(2);
                            changed += usize::from(a[x] != b[x]);
                        }
                    }
                }
                for t in &mut times {
                    t.sort_unstable();
                }
                println!(
                    "{kind:?} {w}x{h} seed {seed}, changed Y {changed}, peak {peak}, Y RMS {:?}, P50 us {} -> {}, P95 us {} -> {}",
                    sum.map(|v| (v / (32 * w * h) as f64).sqrt()),
                    times[0][16],
                    times[1][16],
                    times[0][30],
                    times[1][30]
                );
            }
        }
    }
}
