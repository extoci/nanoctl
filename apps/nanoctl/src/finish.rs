//! Keep the same centre and radius as the sun moves from the lake into the tile.
use super::{
    Flow, State,
    art::{lake, sun_color},
    ease, home, panel,
};
use rune::{Color, Easing, El, Shape, canvas, el};
use std::f32::consts::PI;

fn unit(t: f32) -> f32 {
    t.clamp(0., 1.)
}
fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// When every part has come to rest and the home screen can take over.
pub const LANDED: f32 = 6.3;

pub fn panes(r: f32, t: f32, ink: Color) -> Shape {
    let mut shape = Shape::new();
    let gap = r * 0.05 * t;
    let radius = r * (1. - 10.4 / 11. * t);
    for (i, (x, y)) in [(0., 0.), (r + gap, 0.), (r + gap, r + gap), (0., r + gap)]
        .into_iter()
        .enumerate()
    {
        let mut corners = [0.; 4];
        corners[i] = radius;
        shape = shape.rounded_rect_corners([x, y, r - gap, r - gap], corners, ink);
    }
    shape
}

pub fn render(mut root: El, w: f32, h: f32, f: &Flow, s: &State) -> El {
    let time = f.age();
    let scale = (w / 640.).max(h / 360.);
    let (dx, dy) = (98. * scale, -76. * scale);
    let land = time - 3.5;
    let day = unit(time / 3.2);
    let light = if day < 0.5 {
        2. * day * day
    } else {
        1. - 2. * (1. - day).powi(2)
    };
    if land < 0. {
        let travel = ease(time / 1.6);
        let x = w / 2. + dx * travel;
        let y = mix(h * 0.27, h / 2. + dy, travel) - (PI * travel).sin() * 16.;
        let zoom = mix(1., 25. * scale / 45., travel);
        root = root
            .child(
                canvas(lake(w, h, 1. - light, 1., light))
                    .key("dawn")
                    .size(w, h)
                    .absolute(0., 0.),
            )
            .child(
                s.morph
                    .draw(x, y + 4. * (zoom - 1.), f)
                    .key("sun")
                    .scale(zoom),
            );
        return if time < 0.3 {
            panel::render(root, w, h, f, false)
        } else {
            root
        };
    }

    let desk = home::Desk::new(w, h, s.home.entries(f).len());
    let [left, top, width, height] = desk.tile(0);
    let white = Color::srgb(0xf5f5f4);
    let reveal = land - 1.5;
    if reveal >= 0. {
        root = home::render(root, w, h, s, reveal, true);
    }
    let shrink = Easing::cubic(0.65, 0., 0.15, 1.).eval(unit((land - 1.05) / 1.2));
    let tw = mix(w, width, shrink);
    let th = mix(h, height, shrink);
    root = root.child(
        el().key("tile")
            .size(tw, th)
            .absolute(left * shrink, top * shrink)
            .radius(desk.radius() * shrink)
            .fill(Color::srgb(0x0b0b0b))
            .border(1., Color::srgb(0x2c2c2b).alpha(shrink)),
    );
    if land < 0.9 {
        root = root.child(
            canvas(lake(w, h, 0., 1., 1.))
                .key("day")
                .size(w, h)
                .absolute(0., 0.)
                .opacity(1. - Easing::EASE_IN_OUT.eval(land / 0.9)),
        );
    }
    let centre = ease(land / (1.15 * 0.85));
    let split = ease((land / 1.15 - 0.25) / 0.75);
    let radius = mix(
        25. * scale,
        mix(76., desk.icon(), shrink) * 11. / 24.,
        centre,
    );
    let x = left * shrink + tw / 2. + dx * (1. - centre);
    let y = top * shrink + th / 2. + dy * (1. - centre);
    let icon = if split < 0.002 {
        Shape::new().rounded_rect(
            [0., 0., 2. * radius, 2. * radius],
            radius,
            sun_color().mix(white, centre),
        )
    } else {
        panes(radius, split, sun_color().mix(white, centre))
    };
    root.child(
        canvas(icon)
            .key("mark")
            .size(2. * radius, 2. * radius)
            .absolute(x - radius, y - radius),
    )
}
