//! Keep the same centre and radius as the sun moves from the lake into the tile.
use super::{
    Flow, State,
    art::{Morph, lake, sun_color},
    ease, panel,
};
use rune::{Color, Easing, El, Shape, TextStyle, canvas, el, text};
use std::f32::consts::PI;

fn unit(t: f32) -> f32 {
    t.clamp(0., 1.)
}
fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn panes(r: f32, t: f32, ink: Color) -> Shape {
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

fn label(
    key: &'static str,
    copy: &str,
    x: f32,
    y: f32,
    width: f32,
    size: f32,
    weight: f32,
    ink: Color,
    age: f32,
) -> El {
    let enter = Easing::cubic(0.2, 0.7, 0.2, 1.);
    el().key(key)
        .w(width)
        .center()
        .absolute(x, y + 14. * (1. - enter.eval(unit(age / 0.7))))
        .opacity(enter.eval(unit(age / 0.6)))
        .child(
            text(copy.to_owned())
                .max_w(width)
                .max_lines(1)
                .help_when_truncated(copy)
                .font(TextStyle::new(size, weight).tracking(if size > 24. { -1.15 } else { -0.14 }))
                .color(ink),
        )
}

pub fn render(mut root: El, w: f32, h: f32, f: &Flow, morph: &Morph) -> El {
    let time = f.age();
    let live = f
        .identity
        .as_ref()
        .filter(|_| matches!(f.preview, crate::flow::Preview::Live));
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
                morph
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

    let compact = w <= 520.;
    let gap = if compact { 12. } else { 26. };
    let width = ((w - gap - if compact { 28. } else { 56. }) / 2.).min(200.);
    let height = width * 9. / 16.;
    let left = (w - gap) / 2. - width;
    let right = (w + gap) / 2.;
    let top = h / 2. - height / 2. - if compact { 2. } else { 12. };
    let reveal = land - 1.5;
    let white = Color::srgb(0xf5f5f4);
    let muted = Color::srgb(0xa9a8a5);
    let size = if compact { 13. } else { 16. };
    if reveal >= 0. {
        root = root
            .child(label(
                "title",
                "Your computers",
                0.,
                top - if compact { 66. } else { 84. },
                w,
                32.,
                400.,
                white,
                reveal,
            ))
            .child(label(
                "name",
                live.and_then(|id| id.dns.split('.').next())
                    .unwrap_or("Office PC"),
                left,
                top + height + 18.,
                width,
                size,
                500.,
                white,
                reveal - 0.08,
            ))
            .child(label(
                "local",
                "This computer",
                left,
                top + height + 42.,
                width,
                if compact { 12. } else { 14. },
                400.,
                muted,
                reveal - 0.08,
            ))
            .child(label(
                "next",
                "Your next one",
                right,
                top + height + 18.,
                width,
                size,
                500.,
                Color::srgb(0xb9b8b5),
                reveal - 0.16,
            ))
            .child(label(
                "empty",
                "Not added yet",
                right,
                top + height + 42.,
                width,
                if compact { 12. } else { 14. },
                400.,
                muted,
                reveal - 0.16,
            ));
        let enter = Easing::cubic(0.2, 0.7, 0.2, 1.);
        let mut outline = Shape::new();
        let path = rune::Path::new().polygon(rune::shape::rounded_rect_points(
            [1., 1., width - 2., height - 2.],
            [12.; 4],
        ));
        let border = path.transformed_sampler([0.; 2], [1.; 2]);
        let count = (border.length() / 7.).round() as usize;
        for i in 0..count {
            let at = |offset: f32| {
                border
                    .sample_at((i as f32 + offset) * border.length() / count as f32)
                    .unwrap()
                    .point
            };
            outline = outline.stroke([at(0.), at(0.5)], 1., Color::srgb(0x4a4947));
        }
        root = root.child(
            canvas(outline)
                .key("placeholder")
                .size(width, height)
                .absolute(
                    right,
                    top + 14. * (1. - enter.eval(unit((reveal - 0.16) / 0.7))),
                )
                .opacity(enter.eval(unit((reveal - 0.16) / 0.6))),
        );
        let hint = top + height + if compact { 87. } else { 107. };
        #[cfg(feature = "prealpha")]
        if let Some(id) = live {
            let url = format!("https://{}:{}/", id.dns, crate::protocol::TEST_PORT);
            root = root.child(
                el().key("copy-url")
                    .absolute(0., hint - 8.)
                    .size(w, 50.)
                    .center()
                    .cursor(rune::Cursor::Pointer)
                    .focusable(true)
                    .role("button")
                    .label("Copy address")
                    .opacity(unit((reveal - 0.32) / 0.6))
                    .child(
                        rune::col()
                            .gap(5.)
                            .center()
                            .child(
                                text(url.clone())
                                    .max_w(w - 30.)
                                    .max_lines(1)
                                    .help_when_truncated(url.clone())
                                    .font(TextStyle::new(14., 400.).mono())
                                    .color(white),
                            )
                            .child(
                                text(if f.copied { "Copied" } else { "Copy address" })
                                    .font(TextStyle::new(13., 400.))
                                    .color(muted),
                            ),
                    )
                    .on_press(move |s: &mut State, tx: &mut rune::Tx| {
                        tx.copy(url.clone());
                        s.flow.copied = true;
                    }),
            );
        }
        if live.is_none() {
            let hint_text = if w >= 620. {
                "Install nanoctl on another computer connected to your Tailnet and it’ll show up here."
            } else {
                "Install nanoctl on another computer connected to\nyour Tailnet and it’ll show up here."
            };
            for (i, line) in hint_text.lines().enumerate() {
                root = root.child(label(
                    if i == 0 { "hint" } else { "hint2" },
                    line,
                    0.,
                    hint + 20. * i as f32,
                    w,
                    14.,
                    400.,
                    muted,
                    reveal - 0.32,
                ));
            }
        }
        root = root
            .child(
                text("nanoctl")
                    .key("brand")
                    .font(TextStyle::new(14., 400.).mono())
                    .color(white)
                    .absolute(20., 14.)
                    .opacity(unit(reveal / 0.5)),
            )
            .child(
                el().key("Replay")
                    .role("button")
                    .label(if live.is_some() { "Setup" } else { "Replay" })
                    .focusable(true)
                    .size(72., 30.)
                    .radius(8.)
                    .center()
                    .hover_fill(Color::srgba(0xffffff1a))
                    .absolute(w - 92., 8.)
                    .opacity(unit(reveal / 0.5))
                    .child(
                        text(if live.is_some() { "Setup" } else { "Replay" })
                            .font(TextStyle::new(14., 400.))
                            .color(muted),
                    )
                    .on_press(|s: &mut State| s.flow.restart()),
            );
    }
    let shrink = Easing::cubic(0.65, 0., 0.15, 1.).eval(unit((land - 1.05) / 1.2));
    let tw = mix(w, width, shrink);
    let th = mix(h, height, shrink);
    root = root.child(
        el().key("tile")
            .size(tw, th)
            .absolute(left * shrink, top * shrink)
            .radius(12. * shrink)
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
        mix(76., (height - 2.) * 0.4, shrink) * 11. / 24.,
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
