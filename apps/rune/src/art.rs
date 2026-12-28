use Color as C;
use rune::{Color, El, FillRule, Path, Shape, canvas, el, shape::Gradient};
use std::f32::consts::TAU;

use super::{Flow, Page, ease};
use std::f32::consts::PI;
fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}
fn unit(t: f32) -> f32 {
    t.clamp(0., 1.)
}
fn back(t: f32) -> f32 {
    1. + 2.7 * (t - 1.).powi(3) + 1.7 * (t - 1.).powi(2)
}
fn shimmer(path: &Path, time: f32, span: f32) -> Shape {
    let x = 70. + ((time / 1.7).fract() - 0.5) * span;
    let dim = C::srgb(0x5d6680);
    let y = if span == 260. { 60. } else { 64. };
    Shape::new().fill_path_gradient_with(
        path,
        FillRule::EvenOdd,
        Gradient::linear(
            [x - 45., y - 20.],
            [x + 45., y + 20.],
            [(0., dim), (0.5, C::WHITE), (1., dim)],
        ),
    )
}

fn circle(x: f32, y: f32, r: f32) -> Vec<[f32; 2]> {
    (0..64)
        .map(|i| {
            let a = i as f32 * TAU / 64.;
            [x + r * a.cos(), y + r * a.sin()]
        })
        .collect()
}

// The two outlines start at the bottom centre and run clockwise. Equal distances
// along their perimeters keep the grips from twisting as the lock opens out.
pub struct Morph {
    points: Vec<([f32; 2], [f32; 2])>,
}
impl Default for Morph {
    fn default() -> Self {
        let sample = |svg| Path::from_svg(svg).transformed_sampler([0.; 2], [1.; 2]);
        let lock = sample(
            "M0 45.5H-28A11 11 0 0 1-39 34.5V10.5A11 11 0 0 1-28-.5H-26.5V-12A26.5 26.5 0 0 1 26.5-12V-.5H28A11 11 0 0 1 39 10.5V34.5A11 11 0 0 1 28 45.5Z",
        );
        let pad = sample(
            "M0 19H-12C-21 19-25 25-31 34C-41 47-57 43-57 27C-57 8-46-26-30-31C-20-35-15-28-8-28L8-28C15-28 20-35 30-31C46-26 57 8 57 27C57 43 41 47 31 34C25 25 21 19 12 19Z",
        );
        Self {
            points: (0..240)
                .map(|i| {
                    let u = i as f32 / 240.;
                    (
                        lock.sample_at(u * lock.length()).unwrap().point,
                        pad.sample_at(u * pad.length()).unwrap().point,
                    )
                })
                .collect(),
        }
    }
}
impl Morph {
    pub(super) fn draw(&self, x: f32, y: f32, f: &Flow) -> El {
        let t = f.pad();
        let power = f.power();
        let sun = if f.page == Page::Sunrise {
            ease(f.age() / 1.6)
        } else {
            0.
        };
        let dt = if matches!(f.page, Page::Ready | Page::DriverPresent) && f.exit.is_none() {
            f.done
                .filter(|at| *at <= f.time)
                .map_or(10., |at| f.time - at)
        } else {
            10.
        };
        let mut path = Path::new().polygon(
            self.points
                .iter()
                .enumerate()
                .map(|(i, (a, b))| {
                    let angle = PI / 2. + TAU * i as f32 / 240.;
                    [
                        70. + mix(mix(a[0], b[0], t), 45. * angle.cos(), power),
                        64. + mix(mix(a[1], b[1], t), 45. * angle.sin() - 4., power),
                    ]
                })
                .collect::<Vec<_>>(),
        );
        let h = (1. - t / 0.45).max(0.);
        if h > 0. {
            let mut arch = vec![[70. - 15.5 * h, 58. + 5.5 * h]];
            for i in 0..=32 {
                let a = TAU * i as f32 / 64.;
                arch.push([70. - 15.5 * h * a.cos(), 58. - h * (6. + 15.5 * a.sin())]);
            }
            arch.push([70. + 15.5 * h, 58. + 5.5 * h]);
            path = path.polygon(arch);
        }
        // Erase at full size with animated alpha, as in the canvas reference.
        let mut holes = keyhole(Shape::new(), 1. - unit(t / 0.3));
        let k = unit((t - 0.6) / 0.4) * (1. - unit(power / 0.3));
        if k > 0. {
            let ink = C::WHITE.alpha(k);
            holes = holes
                .rounded_rect([33.5, 53.5, 17., 5.6], 1.8, ink)
                .rounded_rect([39.2, 47.8, 5.6, 17.], 1.8, ink)
                .fill(circle(57., 70., 6.), ink)
                .fill(circle(83., 70., 6.), ink);
            for (i, (dx, dy)) in [(28., -16.), (36., -8.), (28., 0.), (20., -8.)]
                .into_iter()
                .enumerate()
            {
                let hit = (PI * unit((dt - 0.35 - i as f32 * 0.13) / 0.26)).sin();
                holes = holes.fill(
                    circle(70. + dx, 64. + dy, 3.3),
                    C::WHITE.alpha(k * (1. - hit)),
                );
            }
        }
        if power > 0.7 {
            let ink = C::WHITE.alpha(unit((power - 0.7) / 0.3) * (1. - unit(sun / 0.3)));
            holes = holes
                .stroke_path(
                    &Path::arc([70., 62.], 18., 0.72 - PI / 2., 1.5 * PI - 0.72),
                    6.5,
                    rune::LineCap::Round,
                    ink,
                )
                .rounded_rect([66.75, 34.75, 6.5, 25.5], 3.25, ink);
        }
        let shake = (dt / 0.65 * 62.).sin() * 3.2 * (1. - unit(dt / 0.65));
        let level = if f.power_start.is_some() {
            let [_, _, brightness] = f.switch_pose();
            mix(1., mix(0.35, 1., brightness), power * (1. - unit(sun * 2.)))
        } else {
            1.
        };
        let shape = if f.page == Page::Adding && f.exit.is_none() {
            shimmer(&path, f.time, 300.)
        } else {
            Shape::new().fill_path_with(&path, FillRule::EvenOdd, C::WHITE.mix(sun_color(), sun))
        };
        erase(shape, holes)
            .opacity(level)
            .size(140., 128.)
            .absolute(x - 70. + shake, y - 60.)
    }
}

pub(super) fn sun_color() -> C {
    C::srgb(0xffe9c4)
}
pub(super) fn lake(w: f32, h: f32, night: f32, sunset: f32, daylight: f32) -> Shape {
    let s = (w / 640.).max(h / 360.);
    let p = |x: f32, y: f32| [w / 2. + (x - 320.) * s, h / 2. + (y - 180.) * s];
    let rect = |y: f32| {
        let [x, y] = p(0., y);
        [x, y, 640. * s, p(0., 360.)[1] - y]
    };
    let sky = |stops: &[(f32, Color)]| Gradient::linear(p(0., 0.), p(0., 360.), stops);
    let mut scene = Shape::new()
        .rect_gradient(
            rect(0.),
            sky(&[
                (0., C::srgb(0x16243f)),
                (0.45, C::srgb(0x5a5f86)),
                (0.68, C::srgb(0xe79a76)),
                (0.8, C::srgb(0xf6cf9b)),
            ]),
        )
        .rect_gradient(
            rect(0.),
            sky(&[
                (0., C::srgb(0x050913)),
                (0.55, C::srgb(0x101d3a)),
                (0.75, C::srgb(0x2b3d68)),
            ])
            .with_alpha(night),
        );
    if night > 0. {
        let mut seed = 7u64;
        let mut rand = || {
            seed = seed * 16807 % 2147483647;
            seed as f32 / 2147483647.
        };
        for _ in 0..70 {
            let [x, y] = p(rand() * 640., rand().powf(1.4) * 170.);
            let r = (0.35 + rand() * 0.55) * s;
            scene = scene.rounded_rect(
                [x - r, y - r, 2. * r, 2. * r],
                r,
                C::srgb(0xdfe7ff).alpha(night * (0.25 + rand() * 0.55)),
            );
        }
    }
    if daylight > 0. {
        scene = scene.rect_gradient(
            rect(0.),
            sky(&[
                (0., C::srgb(0x3f7fb5)),
                (0.4, C::srgb(0x9cc3d6)),
                (0.62, C::srgb(0xfbdcaa)),
            ])
            .with_alpha(daylight),
        );
    } else {
        let [x, y] = p(418., 205. + 85. * sunset);
        scene = scene.fill(circle(x, y, 25. * s), sun_color());
    }
    scene = scene
        .fill(
            [
                p(0., 214.),
                p(70., 176.),
                p(116., 200.),
                p(190., 138.),
                p(252., 196.),
                p(300., 170.),
                p(372., 218.),
                p(438., 188.),
                p(496., 214.),
                p(566., 162.),
                p(640., 208.),
                p(640., 278.),
                p(0., 278.),
            ],
            C::srgb(0x8a6f86),
        )
        .fill(
            [
                p(0., 246.),
                p(88., 206.),
                p(158., 240.),
                p(242., 192.),
                p(332., 244.),
                p(424., 218.),
                p(504., 248.),
                p(640., 196.),
                p(640., 276.),
                p(0., 276.),
            ],
            C::srgb(0x4d4a6b),
        )
        .rect_gradient(
            rect(258.),
            Gradient::linear(
                p(0., 258.),
                p(0., 360.),
                [(0., C::srgb(0xf3c394)), (1., C::srgb(0x25324d))],
            ),
        );
    let reflection = if daylight > 0. {
        unit(2. * daylight - 1.)
    } else {
        1. - night
    };
    for (a, b, len) in [
        (392., 262., 54.),
        (384., 272., 70.),
        (396., 283., 46.),
        (378., 296., 84.),
    ] {
        let [x, y] = p(a, b);
        scene = scene.rect(
            [x, y, len * s, 2.5 * s],
            C::srgb(0xffe9c4).alpha(0.7 * reflection),
        );
    }
    scene = scene
        .fill(
            [
                p(0., 360.),
                p(0., 262.),
                p(40., 244.),
                p(74., 264.),
                p(112., 256.),
                p(152., 290.),
                p(212., 304.),
                p(262., 360.),
            ],
            C::srgb(0x10182b),
        )
        .fill(
            [
                p(640., 360.),
                p(640., 236.),
                p(598., 252.),
                p(570., 286.),
                p(526., 296.),
                p(490., 336.),
                p(440., 360.),
            ],
            C::srgb(0x10182b),
        );
    for (x, y) in [(56., 254.), (598., 240.)] {
        scene = scene.fill(
            [
                [0., -90.],
                [14., -62.],
                [7., -62.],
                [22., -34.],
                [11., -34.],
                [28., 0.],
                [4., 0.],
                [4., 12.],
                [-4., 12.],
                [-4., 0.],
                [-28., 0.],
                [-11., -34.],
                [-22., -34.],
                [-7., -62.],
                [-14., -62.],
            ]
            .map(|[a, b]| p(x + a, y + b)),
            C::srgb(0x0b1120),
        );
    }
    scene.rect_gradient(
        rect(0.),
        sky(&[
            (0., C::srgba(0x060a161a)),
            (0.5, C::srgba(0x060a1673)),
            (0.75, C::srgba(0x050812db)),
            (1., C::srgba(0x04060df2)),
        ])
        .with_alpha(night),
    )
}

// The reference centres the artwork between the title bar and welcome text.
// Keep the camera and dots in the same coordinates throughout the zoom.
fn origin(w: f32, h: f32) -> (f32, f32) {
    let scale = w / 710.;
    let heading_top = (h - if w <= 520. { 208.75 } else { 187.25 }).round();
    (
        scale,
        40. + ((heading_top - 40. - 236. * scale) * 0.5).max(0.),
    )
}

pub fn computers(w: f32, h: f32, t: f32, laptop: bool) -> El {
    let (cx, cy, sw, sh) = if laptop {
        (566., 149.5, 152., 95.)
    } else {
        (224., 101.5, 304., 171.)
    };
    let (start, top) = origin(w, h);
    let end = (w / sw).max(h / sh);
    let scale = start * (end / start).powf(ease(t / 0.78));
    let g = (scale - start) / (end - start);
    let x = w / 2. - 355. * start * (1. - g) - cx * end * g;
    let y = top * (1. - g) + (h / 2. - cy * end) * g;
    let rect =
        |a: f32, b: f32, c: f32, d: f32| [x + a * scale, y + b * scale, c * scale, d * scale];
    let shell = C::srgb(0x1b1b1a);
    let foot = C::srgb(0x2b2a29);
    let edge = C::srgb(0x3a3937);
    let frame = Shape::new()
        .rounded_rect(rect(64.5, 8.5, 319., 186.), 10.5 * scale, edge)
        .rounded_rect(rect(483.5, 95.5, 165., 108.), 7.5 * scale, edge)
        .rounded_rect(rect(65., 9., 318., 185.), 10. * scale, shell)
        .rect(rect(212., 194., 24., 34.), shell)
        .rounded_rect(rect(172., 226., 104., 7.), 3.5 * scale, foot)
        .rounded_rect(rect(484., 96., 164., 107.), 7. * scale, shell)
        .rounded_rect_corners(
            rect(462., 204., 208., 13.),
            [0., 0., 10. * scale, 10. * scale],
            foot,
        )
        .rounded_rect_corners(
            rect(546., 204., 40., 5.),
            [0., 0., 5. * scale, 5. * scale],
            C::srgb(0x141413),
        );
    let mut root = el()
        .key("computers")
        .size(w, h)
        .absolute(0., 0.)
        .child(canvas(frame).key("cases").size(w, h).absolute(0., 0.));
    for (a, b, c, d, r) in [(72., 16., 304., 171., 5.), (490., 102., 152., 95., 3.)] {
        let [left, top, width, height] = rect(a, b, c, d);
        if left < w && left + width > 0. {
            root = root.child(
                canvas(lake(
                    width,
                    height,
                    ease((t - 0.3) / 0.6),
                    ease((t - 0.2) / 0.6),
                    0.,
                ))
                .key(if a < 100. { "monitor" } else { "laptop" })
                .size(width, height)
                .absolute(left, top)
                .clip_rounded(r * scale),
            );
        }
    }
    root
}

// Same column-major order and seeded trajectories as the setup reference.
// The permutation distributes the dim stars across the body and shackle.
fn lock_dot(i: usize) -> (f32, f32, bool, bool) {
    if i < 15 {
        (
            (i % 5) as f32 - 2.,
            (i / 5) as f32 * 0.95 + 0.1,
            false,
            i == 7,
        )
    } else {
        let (x, y) = [
            (-1.27, -0.67),
            (-1.22, -1.33),
            (-0.67, -2.05),
            (0.67, -2.05),
            (1.22, -1.33),
            (1.27, -0.67),
        ][i - 15];
        (x, y, true, false)
    }
}

fn dots(w: f32, h: f32, f: &Flow, up: f32, merge: f32) -> Shape {
    let (s, top) = origin(w, h);
    let t = f.zoom();
    let lock = ease(f.lock() / 0.7);
    let mut scene = Shape::new();
    let mut seed = 7u64;
    let mut rand = || {
        seed = seed * 16807 % 2147483647;
        seed as f32 / 2147483647.
    };
    for _ in 0..280 {
        rand();
    }
    // Keep the original shake clock through Switch account and Cancel.
    let miss_age = f.since(f.missed_at);
    let bad = unit(miss_age / 0.38) * (1. - unit(f.since(f.clear_at) / 0.45));
    let shake = unit((miss_age - 0.2) / 0.52);
    let nod = if bad > 0. {
        (shake * PI * 5.).sin() * 4. * (1. - shake).powf(1.3)
    } else {
        0.
    };
    for i in 0..21 {
        let c = (i / 3) as f32;
        let r = (i % 3) as f32;
        let k = c - 2.;
        let logo = (0. ..=2.).contains(&k);
        let star_x = if c < 2. {
            0.06 + rand() * 0.26
        } else {
            0.68 + rand() * 0.26
        };
        let star_y = 0.09 + rand() * 0.3;
        let delay = if logo {
            0.1 + (k - 1.).abs() * 0.03 + r * 0.025
        } else {
            rand() * 0.14
        };
        let bend = (rand() - 0.5) * 90.;
        let u = ease((t - 0.1 - delay) / 0.66);
        let arc = (u * PI).sin() * bend;
        let phase = (f.time / 2.4 - c * 0.067 - (r - 1.).abs() * 0.03).rem_euclid(1.);
        let pulse = 0.16 + 0.8 * unit(1. - (phase - 0.18).abs() / 0.2);
        let (bx, by, mut opacity, mut radius) = if logo {
            let lit = r == 1. || (r == 2. && k == 1.);
            (
                w / 2. + (k - 1.) * 25.,
                h * 0.27 + (r - 1.) * 25.,
                if lit { 1. } else { 0.3 },
                7.5,
            )
        } else {
            (
                star_x * w,
                star_y * h,
                0.4 + 0.3 * (f.time * 1.3 + bend).sin(),
                1.7,
            )
        };
        let mut color = C::WHITE;
        if logo {
            let v = 0.5 + 0.5 * (f.time * 5.2 - (k + r) * 0.95).sin();
            opacity = mix(opacity, 0.18 + 0.82 * v * v, f.wave);
            radius = mix(radius, 6.4 + 1.5 * v, f.wave);
            if let Some(done) = f.done.filter(|d| *d <= f.time) {
                let dt = f.time - done;
                let flash = (1. - unit(dt / 0.9)).powi(3);
                opacity = mix(opacity, 1., flash);
                radius += 3. * flash * (unit(dt / 0.35) * PI / 2.).sin();
            }
            if bad > 0. {
                opacity = mix(opacity, mix(1., 0.62, unit((miss_age - 0.2) / 1.1)), bad);
                color = C::srgb_u8(255, mix(255., 112., bad) as u8, mix(255., 105., bad) as u8);
            }
        }
        let ax = w / 2. + (45. + c * 11.3) * s;
        let ay = top + (139. + r * 11.3) * s;
        let (px, py, shackle, hole) = lock_dot(i * 8 % 21);
        let b = (lock * PI).sin() * bend * 0.6;
        let x = mix(mix(ax, bx, u) + arc * 0.5, w / 2. + px * 16.5, lock)
            + b
            + if logo { nod } else { 0. };
        let y = mix(
            mix(ay, by, u) - arc.abs() * 0.35,
            h * 0.27 + 8. + py * 16.5 - if shackle { up } else { 0. },
            lock,
        ) - b.abs() * 0.4;
        let q = mix(mix(2.1 * s, radius, u), 5.4, lock);
        let alpha = mix(mix(pulse, opacity, u), if hole { 0.22 } else { 1. }, lock);
        if hole && merge > 0. {
            continue;
        }
        let q = q * (1. - merge * merge);
        scene = scene.rounded_rect([x - q, y - q, 2. * q, 2. * q], q, color.alpha(alpha));
    }
    scene
}

fn keyhole(shape: Shape, alpha: f32) -> Shape {
    let ink = C::WHITE.alpha(alpha);
    shape
        .fill(circle(70., 82., 5.6), ink)
        .rounded_rect([67.6, 83., 4.8, 13.], 2.4, ink)
}

fn erase(shape: Shape, holes: Shape) -> El {
    canvas(shape).layer_isolated(true).child(
        canvas(holes)
            .size(140., 128.)
            .absolute(0., 0.)
            .blend_mode(rune::BlendMode::DstOut),
    )
}

fn lock_shape(f: &Flow, up: f32, merge: f32) -> El {
    let mut path = Path::new().polygon(rune::shape::rounded_rect_points(
        [31., 63.5, 78., 46.],
        [11.; 4],
    ));
    let arch = |i: usize, r: f32| {
        let a = PI * i as f32 / 64.;
        [70. - r * a.cos(), 52. - up - r * a.sin()]
    };
    let end = mix(63.5, 56. - up, unit(up / 5.));
    path = path.polygon(
        [[43.5, 63.5]]
            .into_iter()
            .chain((0..=64).map(|i| arch(i, 26.5)))
            .chain((0..=24).map(|i| {
                let a = PI * i as f32 / 24.;
                [91. + 5.5 * a.cos(), (end + 5.5 * a.sin()).min(63.5)]
            }))
            .chain((0..=64).rev().map(|i| arch(i, 15.5)))
            .chain([[54.5, 63.5]])
            .collect::<Vec<_>>(),
    );
    let metal = if f.page.busy() && f.exit.is_none() {
        shimmer(&path, f.time, 260.)
    } else {
        Shape::new().fill_path_with(&path, FillRule::EvenOdd, C::WHITE)
    };

    erase(metal, keyhole(Shape::new(), unit((merge - 0.35) / 0.65)))
}

pub fn symbols(w: f32, h: f32, f: &Flow, morph: &Morph) -> El {
    let (x, y) = (w / 2., h * 0.27);
    let merge = unit((f.lock() - 0.7) / 0.3);
    let closed = back(unit(f.since(f.closed) / 0.34) * (1. - unit(f.unlock_age() / 0.45)));
    let up = 10. * (1. - closed);
    let mut root = el().key("symbols").size(w, h).absolute(0., 0.);
    if merge < 1. {
        root = root.child(
            canvas(dots(w, h, f, up, merge))
                .key("dots")
                .size(w, h)
                .absolute(0., 0.),
        );
    }
    if f.pad() > 0. {
        root = root.child(morph.draw(x, y, f).key("controller"));
    } else if merge > 0. {
        let bump = if matches!(f.page, Page::Verified | Page::Locked | Page::Enabled) {
            1. + 0.07 * (unit(f.age() / 0.42) * PI).sin()
        } else {
            1.
        };
        let mut lock = lock_shape(f, up, merge)
            .key("lock")
            .size(140., 128.)
            .absolute(x - 70., y - 60.)
            .scale(bump);
        if merge < 1. {
            // Reveal only the metal under each expanding dot. A crossfade
            // would show a second silhouette before the dots had joined.
            let mut mask = Path::new();
            for i in 0..21 {
                let (dx, dy, shackle, _) = lock_dot(i);
                let radius = 5.4 + if shackle { 34. } else { 15. } * merge * merge;
                mask = mask.polygon(circle(
                    70. + dx * 16.5,
                    68. + dy * 16.5 - if shackle { up } else { 0. },
                    radius,
                ));
            }
            lock = lock.clip_path(&mask);
        }
        root = root.child(lock);
    }
    if let Some(done) = f.done.filter(|d| f.time >= *d && f.time - *d < 1.1) {
        let t = unit((f.time - done) / 1.1);
        let r = 48. + 110. * (1. - (1. - t).powi(3));
        let mut points = circle(x, y, r);
        points.push(points[0]);
        root = root.child(
            canvas(Shape::new().stroke(points, 1.5, C::WHITE.alpha(0.45 * (1. - t))))
                .key("ripple")
                .size(w, h)
                .absolute(0., 0.),
        );
    }
    root
}
