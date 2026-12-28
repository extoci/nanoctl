use super::*;
use Color as C;
use Page::*;
use rune::{Curve, Easing};

pub fn button(label: &'static str, primary: bool, welcome: bool) -> El {
    let (bg, hover) = if primary {
        (C::WHITE, C::srgb(0xe6e5e3))
    } else if welcome {
        (C::srgb(0x2a2a28), C::srgb(0x353533))
    } else {
        (C::srgba(0xffffff1f), C::srgba(0xffffff2e))
    };
    let transition = Curve::tween(0.15, Easing::cubic(0.25, 0.1, 0.25, 1.));
    el().key(label)
        .role("button")
        .label(label)
        .focusable(true)
        .focus_ring(2., 2., C::srgb(0x8fcaff))
        .size(if welcome { 196. } else { 168. }, 42.)
        .center()
        .radius(8.)
        .fill(bg)
        .hover_motion(transition, transition)
        .press_motion(transition, transition)
        .hover_fill(hover)
        .press_scale(0.975)
        .child(
            text(label)
                .font(TextStyle::new(14., 500.).tracking(-0.14))
                .color(C::srgb(if primary { 0x16110e } else { 0xf5f5f4 })),
        )
        .on_press(move |s: &mut State, tx: &mut Tx| {
            #[cfg(target_os = "macos")]
            if label == "Disconnect" {
                s.stream = None;
                s.flow = Flow::default();
                return;
            }
            s.flow.time = tx.clock() as f32;
            if !rune::is_headless() {
                match (s.flow.page, label) {
                    (Controller, "Get driver") => {
                        let _ = tx.open_url("https://github.com/nefarius/ViGEmBus/releases/latest");
                    }
                    (Found, "Open") => {
                        if let Some(url) = s.flow.hosts.get(s.flow.selected) {
                            let _ = tx.open_url(url);
                        }
                        return;
                    }
                    (Download, "Get Tailscale") => {
                        let _ = tx.open_url("https://tailscale.com/download");
                        return;
                    }
                    (Https, "Open Tailscale") if matches!(s.flow.preview, flow::Preview::Live) => {
                        let _ = tx.open_url("https://login.tailscale.com/admin/dns");
                    }
                    _ => {}
                }
            }
            s.activate(label);
        })
}

fn account(f: &Flow, w: f32) -> El {
    let login = f.identity.as_ref().map(|id| id.login.as_str()).unwrap_or(
        if matches!(f.preview, flow::Preview::Live) {
            "Account unavailable"
        } else if f.switched {
            "sam@example.com"
        } else {
            "alex@example.com"
        },
    );
    let initial = login
        .chars()
        .next()
        .unwrap_or('?')
        .to_uppercase()
        .to_string();
    row()
        .center()
        .gap(10.)
        .h(40.)
        .pl(6.)
        .pr(16.)
        .radius(20.)
        .fill(C::srgba(0xffffff14))
        .border(1., C::srgba(0xffffff1f))
        .child(
            el().size(26., 26.)
                .center()
                .radius(13.)
                .fill(C::srgb(0xe79a76))
                .child(
                    text(initial)
                        .font(TextStyle::new(13., 500.))
                        .color(C::srgb(0x241511)),
                ),
        )
        .child(
            text(login.to_owned())
                .max_w(w - 100.)
                .max_lines(1)
                .help_when_truncated(login)
                .font(TextStyle::new(14., 400.))
                .color(C::WHITE),
        )
}

fn startup(f: &Flow) -> El {
    let [x, tint, _] = f.switch_pose();
    row()
        .center()
        .gap(22.)
        .h(49.)
        .pl(16.)
        .pr(12.)
        .radius(12.)
        .fill(C::srgba(0xffffff14))
        .border(1., C::srgba(0xffffff1f))
        .child(
            text("Start nanoctl when I sign in")
                .font(TextStyle::new(15., 400.))
                .color(C::WHITE),
        )
        .child(
            el().key("startup")
                .role("switch")
                .label("Start nanoctl when I sign in")
                .checked(!f.startup_off)
                .disabled(f.page != Startup || f.exit.is_some())
                .focusable(true)
                .size(42., 25.)
                .radius(13.)
                .fill(C::WHITE.alpha(0.2 + 0.8 * tint))
                .child(
                    el().size(19., 19.)
                        .radius(10.)
                        .absolute(3. + 17. * x, 3.)
                        .fill(C::WHITE.mix(C::srgb(0x16110e), tint)),
                )
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.flow.time = tx.clock() as f32;
                    s.flow.toggle();
                }),
        )
}

fn copy(
    page: Page,
    off: bool,
    width: f32,
) -> (&'static str, &'static str, &'static str, &'static str) {
    match page {
        Welcome => (
            "Welcome to",
            "Lightweight, fast remote control and gaming.",
            "Set up this computer",
            "Connect to my computer",
        ),
        Starting => (
            "Starting nanoctl",
            "Waiting for the secure connection.",
            "",
            "",
        ),
        StartError => (
            "Couldn’t start nanoctl",
            "Check Tailscale and make sure port 17337 is free.",
            "",
            "Retry",
        ),
        Removing => ("Removing pre-alpha", "Stopping the test host.", "", ""),
        RemoveError => (
            "Couldn’t remove it",
            "Close any other pre-alpha windows and retry.",
            "",
            "Retry",
        ),
        DriverHelp => (
            "Install ViGEmBus",
            "Run the driver installer from the release page,\nthen check again.",
            "Not now",
            "Check again",
        ),
        Found => (
            "Your computers",
            "Open this host in your browser.",
            "Next",
            "Open",
        ),
        Probe => ("Checking Tailscale", "One second.", "", ""),
        Download => (
            "nanoctl runs on Tailscale",
            "Install Tailscale, then come back here.",
            "Get Tailscale",
            "Check again",
        ),
        Login => (
            "Sign in to Tailscale",
            "Open Tailscale and sign in with the same\naccount you use on your other devices.",
            "",
            "Check again",
        ),
        SwitchHelp => (
            "Switch accounts",
            "Choose another account in Tailscale,\nthen come back here.",
            "",
            "Check again",
        ),
        HostError => (
            "Can’t reach nanoctl",
            "Check that the matching nanoctl host is installed.",
            "",
            "Try again",
        ),
        NetworkError => (
            "Can’t read Tailscale",
            "Open Tailscale and connect with\nyour personal account.",
            "",
            "Try again",
        ),
        Changed => (
            "Your account changed",
            "Go back and confirm your Tailscale account.",
            "",
            "Back",
        ),
        DnsHelp => (
            "Turn on HTTPS",
            "Enable HTTPS certificates in Tailscale,\nthen come back here.",
            "",
            "Check again",
        ),
        Blocked => (
            "HTTPS is unavailable",
            "Check MagicDNS and the HTTPS setting\nin your nanoctl configuration.",
            "",
            "Try again",
        ),
        Confirm => (
            "Secure this computer",
            "Getting a certificate makes this name public.\nYour computer stays private.",
            "",
            "Get certificate",
        ),
        CertError => (
            "Certificate unavailable",
            "Check your Tailscale permissions and try again.",
            "",
            "Get certificate",
        ),
        Verified => (
            "HTTPS is ready",
            "This build stops here. Remote access\nhas not been changed.",
            "",
            "Back",
        ),
        Missing => (
            "nanoctl runs on Tailscale",
            "It’s a private network for your devices,\nfree for personal use.",
            "",
            "Install Tailscale",
        ),
        Installing => ("Installing Tailscale", "Hang tight.", "", ""),
        Fresh => (
            "Sign in to Tailscale",
            "Use the same account on every device.",
            "",
            "Sign in",
        ),
        SignedOut => (
            "You already have Tailscale",
            "Sign in with the same account you use\non your other devices.",
            "",
            "Sign in",
        ),
        Account => (
            "You already have Tailscale",
            "Use this same account on every device.",
            "Switch account",
            "Continue",
        ),
        Warn => (
            "Switch accounts?",
            "This switches Tailscale for your\nwhole computer, not just nanoctl.",
            "Cancel",
            "Switch",
        ),
        Browser => (
            "Finish in your browser",
            "We’ll be right here.",
            "Cancel",
            "",
        ),
        SignedIn => (
            "You’re connected",
            "Use this same account on every device.",
            "Switch account",
            "Continue",
        ),
        Checking => ("Checking HTTPS", "One second.", "", ""),
        Https => (
            "One more click",
            if width >= 455. {
                "Turn on HTTPS so your devices can connect securely. It makes\nthis computer’s Tailscale name public, not the computer."
            } else {
                "Turn on HTTPS so your devices can\nconnect securely. It makes this computer’s\nTailscale name public, not the computer."
            },
            "",
            "Open Tailscale",
        ),
        Enable => (
            "Click Enable",
            "It’s on the page we just opened.",
            "Cancel",
            "",
        ),
        Certificate => (
            "Securing this computer",
            "Getting its certificate. This can take a few seconds.",
            "",
            "",
        ),
        Enabled => ("HTTPS is already on", "Nothing to do here.", "", "Continue"),
        Locked => (
            "You’re all locked in",
            "You won’t have to do that again.",
            "",
            "Continue",
        ),
        Controller => (
            "Playing with a controller?",
            "We’ll add a small driver so your games can see it.",
            "Not now",
            "Add it",
        ),
        Adding => ("Adding controller support", "Hang tight.", "", ""),
        DriverPresent => (
            "Controllers are ready",
            "The driver’s already here. Nothing to do.",
            "",
            "Continue",
        ),
        Ready => (
            "Controllers are ready",
            "Xbox and PlayStation controllers both work.",
            "",
            "Continue",
        ),
        Startup | Sunrise => (
            "Start with your PC",
            if off {
                "You’ll have to open nanoctl yourself each time."
            } else {
                "So you never have to open it yourself."
            },
            "",
            "Continue",
        ),
        Finding => ("Finding your computers", "One second.", "", ""),
        Empty => (
            "No computers found",
            "We couldn’t find any nanoctl hosts on your Tailnet.\nSet one up with this Tailscale account, then try again.",
            "Switch account",
            "Try again",
        ),
    }
}

pub fn render(mut root: El, w: f32, h: f32, f: &Flow, reduced_motion: bool) -> El {
    let age = f.age();
    let delay = if f.page == Empty && f.previous == Finding {
        0.48
    } else {
        0.
    };
    let (page, elapsed, leaving) = if f.page == Sunrise {
        (f.previous, age, true)
    } else if f.exit.is_some() {
        if f.unlock_age() < 1.05 {
            (f.page, age, true)
        } else {
            (Welcome, f.unlock_age() - 1.05, false)
        }
    } else if f.page == Welcome {
        (Welcome, 1., false)
    } else if f.previous == Welcome {
        if age < 1.75 {
            (Welcome, age, true)
        } else {
            (f.page, age - 1.75, false)
        }
    } else if age < delay + 0.23 {
        (f.previous, (age - delay).max(0.), true)
    } else {
        (f.page, age - delay - 0.23, false)
    };
    let welcome = page == Welcome;
    let narrow = w <= 520.;
    let (heading, description, first, second) = match page {
        Controller if matches!(f.preview, flow::Preview::Live) => (
            "Playing with a controller?",
            "ViGEmBus lets games use your controller.\nGet the driver from its release page.",
            "Not now",
            "Get driver",
        ),
        Found if f.hosts.len() == 1 => (
            "Your computer",
            "Open this host in your browser.",
            "",
            "Open",
        ),
        _ => copy(page, f.startup_off, w),
    };
    let title_size = if narrow { 28. } else { 38. };
    let title = text(heading)
        .font(TextStyle::new(title_size, 400.).tracking(-0.036 * title_size))
        .color(C::srgb(0xf5f5f4));
    let title = if welcome {
        row().center().gap(9.).child(title).child(
            el().center()
                .size(if narrow { 108. } else { 152.5 }, title_size * 1.34 + 2.)
                .radius(9.)
                .fill(C::srgb(0x1a1a19))
                .border(1., C::srgb(0x30302e))
                .child(
                    text("nanoctl")
                        .font(
                            TextStyle::new(title_size * 0.86, 400.)
                                .mono()
                                .tracking(-0.04 * title_size * 0.86),
                        )
                        .color(C::WHITE),
                ),
        )
    } else {
        title
    };
    let has_link = matches!(page, Account | Missing | SignedOut | Download);
    let inline_link = page == Account && w >= 414.;
    let mut sub = if inline_link { row().gap(3.5) } else { col() }.center();
    let font = TextStyle::new(15., 400.).tracking(-0.02);
    let color = C::srgb(if welcome { 0xb3b2af } else { 0xcfd3de });
    for line in description.lines() {
        sub = sub.child(text(line).font(font).color(color).h(21.75));
    }
    if has_link {
        sub = sub.child(
            text("Why Tailscale?")
                .key("why")
                .cursor(rune::Cursor::Pointer)
                .decorations(vec![rune::Span::new(0, 14).underline(C::srgba(0xffffff66))])
                .role("link")
                .focusable(true)
                .font(font)
                .color(C::WHITE)
                .h(21.75)
                .on_press(|_: &mut State, tx: &mut Tx| {
                    let _ = tx.open_url(
                        "https://github.com/extoci/nanoctl/blob/master/docs/FAQ.md#why-tailscale",
                    );
                }),
        );
    }
    let stacked = narrow && welcome;
    let mut actions = if stacked { col() } else { row() }.gap(10.).center();
    for (label, primary) in [(first, welcome), (second, !welcome)] {
        if !label.is_empty() {
            let b = button(label, primary, welcome).disabled(leaving);
            actions = actions.child(if stacked { b.w(w - 32.) } else { b });
        }
    }
    let bottom = h - if narrow { 24. } else { 42. };
    let buttons_y = bottom - if stacked { 94. } else { 42. };
    let show_dns = matches!(page, Confirm | CertError | Found);
    let extra = if page.account() || show_dns {
        56.
    } else if page == Startup {
        67.
    } else {
        0.
    };
    let lines = description.lines().count() as f32 + if has_link && !inline_link { 1. } else { 0. };
    let sub_y = buttons_y - 26. - extra - lines * 21.75;
    let mut layers = Vec::with_capacity(4);
    let mut layer = |key: &'static str, child: El, y: f32, i: f32| {
        let progress = |duration: f32| {
            if leaving {
                1. - Easing::EASE_IN.eval((elapsed / 0.22).min(1.))
            } else {
                Easing::cubic(0.2, 0.7, 0.2, 1.)
                    .eval(((elapsed - 0.07 * i) / duration).clamp(0., 1.))
            }
        };
        let t = progress(0.6);
        if t > 0. {
            let item = el()
                .key(key)
                .w(w)
                .center()
                .absolute(0., y + 14. * (1. - progress(0.7)))
                .opacity(t)
                .child(child);
            layers.push(item);
        }
    };
    layer(
        "heading",
        title,
        sub_y - 8. - title_size * 1.25 + if welcome { -2. } else { -0.5 },
        0.,
    );
    layer("description", sub, sub_y + 1.5, 1.);
    if page.account() {
        layer("account", account(f, w), buttons_y - 64., 3.);
    }
    if let Some(id) = f.identity.as_ref().filter(|_| show_dns) {
        let dns = if page == Found {
            f.hosts.get(f.selected).unwrap_or(&id.dns)
        } else {
            &id.dns
        };
        let name = text(dns.clone())
            .font(TextStyle::new(14., 400.).mono())
            .max_w(w - 40.)
            .max_lines(1)
            .help_when_truncated(dns.clone())
            .color(C::WHITE);
        layer("dns", name, buttons_y - 54., 3.);
    }
    if page == Startup {
        layer("launch", startup(f), buttons_y - 73., 2.);
    }
    // In the setup panel the buttons are child five, outside the CSS stagger.
    layer("actions", actions, buttons_y, if welcome { 2. } else { 0. });
    root = root.children(layers);
    let hiding_back = f.exit.is_some() || f.page == Sunrise;
    let back_age = if hiding_back {
        age
    } else {
        f.time - f.zoom_start - 1.75
    };
    let progress = Easing::cubic(0.25, 0.1, 0.25, 1.).eval((back_age / 0.3).clamp(0., 1.));
    let back_alpha = if hiding_back { 1. - progress } else { progress };
    if !welcome && !matches!(f.page, Starting | Removing) && back_alpha > 0. {
        root = root.child(
            el().key(if matches!(page, Changed | Verified) {
                "back-arrow"
            } else {
                "Back"
            })
            .opacity(back_alpha)
            .disabled(hiding_back)
            .role("button")
            .label("Back")
            .focusable(true)
            .size(32., 32.)
            .absolute(10., 7.)
            .center()
            .radius(8.)
            .hover_fill(C::srgba(0xffffff1a))
            .press_scale(0.975)
            .child(
                rune::canvas(rune::Shape::new().stroke(
                    [[10., 3.], [5., 8.], [10., 13.]],
                    1.6,
                    C::srgb(0xcfd3de),
                ))
                .size(16., 16.),
            )
            .on_press(move |s: &mut State, tx: &mut Tx| {
                if reduced_motion {
                    s.flow.restart();
                } else {
                    s.flow.time = tx.clock() as f32;
                    s.flow.back();
                }
            }),
        );
    }
    root
}
