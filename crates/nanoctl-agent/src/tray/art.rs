//! Logical pixels and timings follow docs/design/connected-toast-mockup.html.
use tiny_skia::{Color, FillRule, Paint, Path, PathBuilder, Pixmap, Rect, Transform};
use ttf_parser::{Face, OutlineBuilder};

pub const HEIGHT: f32 = 108.;
pub const BUTTON: f32 = 96.;

pub struct Card {
    title: Path,
    detail: Path,
    button: Option<Path>,
    pub width: f32,
}

struct Outline(PathBuilder);
impl OutlineBuilder for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.move_to(x, y)
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.0.line_to(x, y)
    }
    fn quad_to(&mut self, x: f32, y: f32, a: f32, b: f32) {
        self.0.quad_to(x, y, a, b)
    }
    fn curve_to(&mut self, x: f32, y: f32, a: f32, b: f32, c: f32, d: f32) {
        self.0.cubic_to(x, y, a, b, c, d)
    }
    fn close(&mut self) {
        self.0.close()
    }
}

fn label(text: &str, size: f32, medium: bool, max: f32) -> (Path, f32) {
    let data: &[u8] = if medium {
        include_bytes!("../../../../apps/nanoctl/assets/fonts/Geist-Medium.ttf")
    } else {
        include_bytes!("../../../../apps/nanoctl/assets/fonts/Geist-Regular.ttf")
    };
    let font = Face::parse(data, 0).unwrap();
    let scale = size / font.units_per_em() as f32;
    let mut path = PathBuilder::new();
    let mut x = 0.;
    let chars: Vec<_> = text.chars().filter_map(|c| font.glyph_index(c)).collect();
    let advance = |g| font.glyph_hor_advance(g).unwrap_or_default() as f32 * scale - size * 0.01;
    let overflow = chars.iter().copied().map(advance).sum::<f32>() > max;
    for mut glyph in chars {
        let last = overflow && x + advance(glyph) + size > max;
        if last {
            glyph = font.glyph_index('…').unwrap_or(glyph);
        }
        let mut outline = Outline(PathBuilder::new());
        font.outline_glyph(glyph, &mut outline);
        if let Some(p) = outline.0.finish() {
            path.push_path(
                &p.transform(Transform::from_scale(scale, -scale).post_translate(x, 0.))
                    .unwrap(),
            );
        }
        x += advance(glyph);
        if last {
            break;
        }
    }
    (path.finish().unwrap(), x)
}

impl Card {
    pub fn new(name: &str, control: bool, ended: bool) -> Self {
        let title = if ended {
            "Disconnected".into()
        } else {
            format!("{name} connected")
        };
        let detail = if ended {
            format!("{name} can’t see this PC anymore")
        } else if control {
            "Can see and control this PC".into()
        } else {
            "Can see this PC".into()
        };
        let (title, w) = label(&title, 15., true, 260.);
        let (detail, d) = label(&detail, 13., false, 260.);
        let button = (!ended).then(|| label("Disconnect", 13., true, BUTTON).0);
        Self {
            title,
            detail,
            button,
            width: 62. + w.max(d) + 12. + if ended { 0. } else { 20. + BUTTON },
        }
    }
}

pub fn ease(t: f32, [x1, y1, x2, y2]: [f32; 4]) -> f32 {
    if t <= 0. {
        return 0.;
    }
    if t >= 1. {
        return 1.;
    }
    let curve = |u: f32, a: f32, b: f32| 3. * u * (1. - u) * ((1. - u) * a + u * b) + u * u * u;
    let (mut lo, mut hi) = (0., 1.);
    for _ in 0..14 {
        let m = (lo + hi) * 0.5;
        if curve(m, x1, x2) < t {
            lo = m;
        } else {
            hi = m;
        }
    }
    curve(lo, y1, y2)
}

fn rounded(x: f32, y: f32, w: f32, h: f32, r: f32) -> Path {
    let mut p = PathBuilder::new();
    let c = r * 0.447715;
    p.move_to(x + r, y);
    p.line_to(x + w - r, y);
    p.cubic_to(x + w - c, y, x + w, y + c, x + w, y + r);
    p.line_to(x + w, y + h - r);
    p.cubic_to(x + w, y + h - c, x + w - c, y + h, x + w - r, y + h);
    p.line_to(x + r, y + h);
    p.cubic_to(x + c, y + h, x, y + h - c, x, y + h - r);
    p.line_to(x, y + r);
    p.cubic_to(x, y + c, x + c, y, x + r, y);
    p.close();
    p.finish().unwrap()
}

fn symbol(os: &str) -> Path {
    let mut p = PathBuilder::new();
    match os {
        "ios" | "macos" | "darwin" | "ipados" => {
            // Apple mark from the approved toast.
            p.move_to(12.152, 6.896);
            p.cubic_to(11.204, 6.896, 9.737, 5.818, 8.192, 5.856);
            p.cubic_to(6.152, 5.883, 4.282, 7.039, 3.231, 8.87);
            p.cubic_to(1.114, 12.545, 2.685, 17.973, 4.75, 20.96);
            p.cubic_to(5.763, 22.414, 6.958, 24.05, 8.542, 23.999);
            p.cubic_to(10.062, 23.934, 10.632, 23.012, 12.477, 23.012);
            p.cubic_to(14.308, 23.012, 14.827, 23.999, 16.437, 23.96);
            p.cubic_to(18.074, 23.934, 19.113, 22.48, 20.113, 21.012);
            p.cubic_to(21.269, 19.324, 21.749, 17.687, 21.775, 17.597);
            p.cubic_to(21.736, 17.584, 18.593, 16.376, 18.555, 12.74);
            p.cubic_to(18.529, 9.7, 21.035, 8.246, 21.152, 8.181);
            p.cubic_to(19.723, 6.091, 17.529, 5.857, 16.762, 5.805);
            p.cubic_to(14.762, 5.649, 13.087, 6.895, 12.152, 6.895);
            p.move_to(15.53, 3.83);
            p.cubic_to(16.373, 2.818, 16.93, 1.403, 16.775, 0.0);
            p.cubic_to(15.568, 0.052, 14.113, 0.805, 13.243, 1.818);
            p.cubic_to(12.463, 2.714, 11.789, 4.156, 11.97, 5.532);
            p.cubic_to(13.308, 5.636, 14.685, 4.844, 15.529, 3.831);
        }
        "windows" => {
            for x in [1., 12.6] {
                for y in [1., 12.6] {
                    p.push_rect(Rect::from_xywh(x, y, 10.4, 10.4).unwrap());
                }
            }
        }
        _ => {
            p.push_path(&rounded(2., 3., 20., 14., 2.));
            p.push_path(&rounded(7., 19., 10., 2., 1.));
        }
    }
    p.finish().unwrap()
}

pub struct Frame {
    pub width: f32,
    pub opacity: f32,
    pub icon: f32,
    pub glow: f32,
    pub text: f32,
    pub shift: f32,
    pub hover: f32,
    pub pressed: bool,
}

pub fn paint(card: &Card, os: &str, f: &Frame, scale: f32) -> Pixmap {
    let mut pix = Pixmap::new(
        ((f.width + 32.) * scale).ceil() as u32,
        (HEIGHT * scale).ceil() as u32,
    )
    .unwrap();
    let mut draw = |path: &Path, rgb: u32, alpha: f32, transform: Transform| {
        if alpha <= 0. {
            return;
        }
        let mut ink = Paint::default();
        ink.set_color(Color::from_rgba8(
            (rgb >> 16) as u8,
            (rgb >> 8) as u8,
            rgb as u8,
            (alpha * 255.).round() as u8,
        ));
        pix.fill_path(
            path,
            &ink,
            FillRule::Winding,
            transform.post_translate(16., 16.).post_scale(scale, scale),
            None,
        );
    };
    let origin = Transform::identity();
    let r = 30. - 12. * f.opacity;
    for i in 1..=15 {
        let d = i as f32;
        draw(
            &rounded(-d, 10. - d, f.width + 2. * d, 60. + 2. * d, r + d),
            0,
            0.034 * f.opacity,
            origin,
        );
    }
    draw(
        &rounded(-1., -1., f.width + 2., 62., r + 1.),
        0xffffff,
        0.14 * f.opacity,
        origin,
    );
    draw(
        &rounded(0., 0., f.width, 60., r),
        0x0b0b0b,
        0.96 * f.opacity,
        origin,
    );
    for i in 1..=10 {
        draw(
            &PathBuilder::from_circle(30., 30., 20. + i as f32).unwrap(),
            0xffd9a0,
            0.088 * f.glow,
            origin,
        );
    }
    let g = f.glow;
    let color = 0xf5f5f4 + (10. * g) as u32 * 65536 - (12. * g) as u32 * 256 - (48. * g) as u32;
    draw(
        &PathBuilder::from_circle(30., 30., 20.).unwrap(),
        color,
        1.,
        origin,
    );
    if f.icon > 0. {
        let s = f.icon * 20. / 24.;
        draw(
            &symbol(os),
            0x0b0b0b,
            1.,
            Transform::from_translate(-12., -12.)
                .post_scale(s, s)
                .post_rotate(-30. * (1. - f.icon))
                .post_translate(30., 30.),
        );
    }
    if f.text > 0. {
        // Reveal content through the card's right edge as it expands.
        let mut layer = Pixmap::new(
            (card.width * scale).ceil() as u32,
            (60. * scale).ceil() as u32,
        )
        .unwrap();
        let mut fill = |path: &Path, rgb: u32, alpha: f32, x: f32, y: f32| {
            let mut ink = Paint::default();
            ink.set_color_rgba8(
                (rgb >> 16) as u8,
                (rgb >> 8) as u8,
                rgb as u8,
                (alpha * 255.) as u8,
            );
            layer.fill_path(
                path,
                &ink,
                FillRule::Winding,
                Transform::from_translate(x + f.shift, y).post_scale(scale, scale),
                None,
            );
        };
        fill(&card.title, 0xf5f5f4, 1., 62., 26.);
        fill(&card.detail, 0xa9a8a5, 1., 62., 45.);
        if let Some(button) = &card.button {
            let x = card.width - 12. - BUTTON;
            let inset = if f.pressed { 1. } else { 0. };
            fill(
                &rounded(
                    x + inset,
                    13. + inset,
                    BUTTON - 2. * inset,
                    34. - 2. * inset,
                    9.,
                ),
                0xffffff,
                0.11 + 0.078 * f.hover,
                0.,
                0.,
            );
            fill(
                button,
                0xf5f5f4,
                1.,
                x + (BUTTON - button.bounds().width()) / 2.,
                35.,
            );
        }
        let mut mask = tiny_skia::Mask::new(pix.width(), pix.height()).unwrap();
        mask.fill_path(
            &rounded(16., 16., f.width, 60., r),
            FillRule::Winding,
            true,
            Transform::from_scale(scale, scale),
        );
        pix.draw_pixmap(
            (16. * scale).round() as i32,
            (16. * scale).round() as i32,
            layer.as_ref(),
            &tiny_skia::PixmapPaint {
                opacity: f.text,
                ..Default::default()
            },
            origin,
            Some(&mask),
        );
    }
    pix
}
