//! Scene painter for the Ada portrait: a close port of the demo's `draw()`,
//! `eye()`, `mouth()` and `props()` onto our small Canvas2D layer.

use crate::canvas::{
    Canvas, arc, ellipse as oval, finish, linear, radial, rect, rgb, rgba, round_rect,
};
use crate::portrait::{Ada, Pose, Proj, Smoke, U, mix};
use tiny_skia::{Color, Path, PathBuilder, Transform};

const PI: f32 = std::f32::consts::PI;
fn skin() -> Color {
    rgb(0xefcaca)
}
fn skin2() -> Color {
    rgb(0x80566f)
}

/// The demo's path language: `m`/`l` take one point, `q` two, `c` three.
#[derive(Clone, Copy)]
enum Seg {
    M(f32, f32),
    L(f32, f32),
    Q(f32, f32, f32, f32),
    C(f32, f32, f32, f32, f32, f32),
}

fn add_segs(b: &mut PathBuilder, proj: Option<&Proj>, dz: f32, segs: &[Seg]) {
    let pt = |x: f32, y: f32| match proj {
        Some(p) => p.p(x, y, dz),
        None => (x, y),
    };
    for &seg in segs {
        match seg {
            Seg::M(x, y) => {
                let (x, y) = pt(x, y);
                b.move_to(x, y);
            }
            Seg::L(x, y) => {
                let (x, y) = pt(x, y);
                b.line_to(x, y);
            }
            Seg::Q(x1, y1, x, y) => {
                let (x1, y1) = pt(x1, y1);
                let (x, y) = pt(x, y);
                b.quad_to(x1, y1, x, y);
            }
            Seg::C(x1, y1, x2, y2, x, y) => {
                let (x1, y1) = pt(x1, y1);
                let (x2, y2) = pt(x2, y2);
                let (x, y) = pt(x, y);
                b.cubic_to(x1, y1, x2, y2, x, y);
            }
        }
    }
}

/// Projected path (the demo's `path(cmds, dz)`).
fn hpath(proj: &Proj, segs: &[Seg], dz: f32) -> Path {
    let mut b = PathBuilder::new();
    add_segs(&mut b, Some(proj), dz, segs);
    finish(b)
}

fn hpath_closed(proj: &Proj, segs: &[Seg], dz: f32) -> Path {
    let mut b = PathBuilder::new();
    add_segs(&mut b, Some(proj), dz, segs);
    b.close();
    finish(b)
}

/// Unprojected path.
fn rpath(segs: &[Seg]) -> Path {
    let mut b = PathBuilder::new();
    add_segs(&mut b, None, 0.0, segs);
    finish(b)
}

fn rpath_closed(segs: &[Seg]) -> Path {
    let mut b = PathBuilder::new();
    add_segs(&mut b, None, 0.0, segs);
    b.close();
    finish(b)
}

/// Soft radial glow in head space: translate, scale, paint a unit gradient.
#[allow(clippy::too_many_arguments)]
fn glow(
    c: &mut Canvas,
    proj: &Proj,
    x: f32,
    y: f32,
    rx: f32,
    ry: f32,
    (r, g, b): (u8, u8, u8),
    a: f32,
    dz: f32,
) {
    let (px, py) = proj.p(x, y, dz);
    c.save();
    c.translate(px, py);
    c.scale(rx, ry);
    c.fill_rect(
        -1.0,
        -1.0,
        2.0,
        2.0,
        radial(
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            1.0,
            &[
                (0.0, rgba(r, g, b, a)),
                (0.5, rgba(r, g, b, a * 0.55)),
                (1.0, rgba(r, g, b, 0.0)),
            ],
        ),
    );
    c.restore();
}

fn bar(c: &mut Canvas, x1: f32, y1: f32, x2: f32, y2: f32, color: Color, w: f32) {
    c.set_line_cap_round();
    let p = rpath(&[Seg::M(x1, y1), Seg::L(x2, y2)]);
    c.stroke(&p, color, w);
}

fn finger(c: &mut Canvas, x1: f32, y1: f32, x2: f32, y2: f32, w: f32) {
    bar(c, x1, y1, x2, y2, skin2(), w + 4.0);
    bar(c, x1, y1 - 1.0, x2, y2 - 1.0, skin(), w - 1.0);
    let a = (y2 - y1).atan2(x2 - x1);
    c.fill(
        &oval(x2 + a.cos() * 5.0, y2 + a.sin() * 5.0 - 1.0, 10.0, 5.0, a),
        rgb(0x08060d),
    );
    c.fill(
        &oval(x2 + a.cos() * 3.0, y2 + a.sin() * 3.0 - 3.0, 4.0, 1.4, a),
        rgb(0xa9b6dc),
    );
}

/// Put a prop at `x, y` turned by `a`, with the sleeve running from the hand
/// off the bottom of the frame.
#[allow(clippy::too_many_arguments)]
fn held_(
    c: &mut Canvas,
    x: f32,
    y: f32,
    a: f32,
    hx: f32,
    hy: f32,
    side: f32,
    body: impl FnOnce(&mut Canvas),
) {
    let wx = x + hx * a.cos() - hy * a.sin();
    let wy = y + hx * a.sin() + hy * a.cos();
    let ex = wx + side * 74.0;
    let ey = (wy + 130.0).max(540.0);
    bar(c, wx + side * 8.0, wy + 12.0, ex, ey, rgb(0x6b5c92), 52.0);
    bar(c, wx + side * 8.0, wy + 12.0, ex, ey, rgb(0x2e2545), 46.0);
    c.save();
    c.translate(x, y);
    c.rotate(a);
    body(c);
    c.restore();
}

/// Piecewise-linear interpolation through `(u, x, y)` control points; `u` is
/// split into `n` equal segments where `n = points.len() - 1`.
fn at(u: f32, pts: &[(f32, f32)]) -> (f32, f32) {
    let n = pts.len() - 1;
    let f = u * n as f32;
    let i = (f as usize).min(n - 1);
    let t = f - i as f32;
    (
        mix(pts[i].0, pts[i + 1].0, t),
        mix(pts[i].1, pts[i + 1].1, t),
    )
}

fn eye(c: &mut Canvas, proj: &Proj, pose: &Pose, s: f32) {
    let lid = pose.e[3] * (1.0 - pose.blink) * pose.lid_mul;
    let o = lid.clamp(0.0, 1.15);
    let sm = pose.e[0].max(0.0);
    let ix = s * 19.0;
    let ox = s * 61.0;
    let iy = 5.0;
    let oy = -2.0;
    let up = mix(7.0, -18.0, o);
    let lo = mix(8.0, 13.0 - sm * 3.0, o.min(1.0));
    let upper = Seg::C(
        s * 27.0,
        mix(9.0, up - 1.0, o),
        s * 46.0,
        mix(11.0, up - 4.0, o),
        ox,
        oy,
    );
    glow(c, proj, s * 42.0, -7.0, 41.0, 27.0, (40, 14, 48), 0.95, 0.0);
    glow(
        c,
        proj,
        s * 60.0,
        -15.0,
        27.0,
        15.0,
        (128, 34, 92),
        0.8,
        0.0,
    );
    glow(c, proj, s * 15.0, 6.0, 8.0, 7.0, (255, 240, 248), 0.85, 0.0);
    if o > 0.06 {
        c.save();
        let eye_shape = hpath_closed(
            proj,
            &[Seg::M(ix, iy), upper, Seg::Q(s * 44.0, lo + 3.0, ix, iy)],
            0.0,
        );
        c.fill(&eye_shape, rgb(0xefe6ea));
        c.clip(&eye_shape);
        let ex = s * 39.0 + pose.gx * 9.0;
        let ey = -1.0 + pose.gy * 6.0;
        let (x, y) = proj.p(ex, ey, 0.0);
        c.fill(&oval(x, y, 13.2 * proj.cyaw, 13.8, 0.0), rgb(0x1b4a8c));
        c.fill(
            &oval(x, y + 2.0, 10.5 * proj.cyaw, 10.5, 0.0),
            rgb(0x6cc4ff),
        );
        c.fill(&oval(x, y, 5.6, 6.0, 0.0), rgb(0x0b0912));
        c.stroke(&arc(x - 2.0, y - 3.0, 5.2, 0.0, 7.0), rgb(0xffffff), 2.6);
        let shade = hpath(
            proj,
            &[
                Seg::M(ix, iy - 14.0),
                Seg::L(ox, oy - 14.0),
                Seg::L(ox, oy + 1.0),
                Seg::Q(s * 42.0, up + 5.0, ix, iy),
            ],
            0.0,
        );
        c.fill(&shade, rgba(20, 10, 30, 0.42));
        c.restore();
    }
    c.set_line_cap_round();
    // liner and wing
    let liner = hpath(
        proj,
        &[
            Seg::M(ix - s * 3.0, iy + 2.0),
            Seg::L(ix, iy),
            upper,
            Seg::L(s * 82.0, -21.0),
        ],
        0.0,
    );
    c.stroke(&liner, rgb(0x08050e), 6.4);
    let wing = hpath(
        proj,
        &[
            Seg::M(s * 56.0, 3.0),
            Seg::Q(s * 68.0, -4.0, s * 81.0, -20.0),
        ],
        0.0,
    );
    c.stroke(&wing, rgb(0x08050e), 5.0);
    for (x, h) in [(34.0f32, 8.0f32), (43.0, 11.0), (52.0, 14.0), (60.0, 16.0)] {
        let y = mix(8.0, up + (x - 41.0).abs() * 0.35, o);
        let lash = hpath(
            proj,
            &[
                Seg::M(s * x, y),
                Seg::Q(s * (x + 3.0), y - h * 0.6, s * (x + 9.0), y - h),
            ],
            0.0,
        );
        c.stroke(&lash, rgb(0x08050e), 2.8);
    }
    let lower = hpath(
        proj,
        &[
            Seg::M(s * 26.0, lo - 1.0),
            Seg::Q(s * 46.0, lo + 3.0, ox, oy + 2.0),
        ],
        0.0,
    );
    c.stroke(&lower, rgba(20, 6, 26, 0.8), 2.8);

    let b = pose.e[1] * 8.0 + pose.brow * 6.0;
    let t = pose.e[2] * 8.0;
    c.set_line_join_round();
    let brow = hpath_closed(
        proj,
        &[
            Seg::M(s * 17.0, -30.0 - b - t),
            Seg::Q(s * 36.0, -37.0 - b - t * 0.3, s * 56.0, -42.0 - b),
            Seg::Q(s * 68.0, -39.0 - b, s * 79.0, -28.0 - b + t * 0.4),
            Seg::Q(s * 66.0, -34.0 - b, s * 55.0, -35.5 - b),
            Seg::Q(s * 36.0, -30.0 - b - t * 0.3, s * 18.0, -23.0 - b - t),
        ],
        0.0,
    );
    c.fill(&brow, rgb(0x1d1430));
    c.stroke(&brow, rgb(0x1d1430), 1.6);
}

fn mouth(c: &mut Canvas, proj: &Proj, pose: &Pose) {
    let [j, wide, round, press, tuck, teeth, tongue] = pose.m;
    let sm = pose.e[0];
    let my = 71.0;
    let po = pose.e[5];
    let w = (32.0 + wide * 8.0 + sm * 7.0) * (1.0 - round * 0.42) * (1.0 - po * 0.2);
    let corner = my - sm * if sm > 0.0 { 11.0 } else { 9.0 } + j * 5.0 + po * 2.0;
    let gap_up = j * 5.0 * (1.0 - press);
    let gap_dn = (j * 27.0 + round * 3.0) * (1.0 - press);
    let fat = 1.32 + round * 0.25 - press * 0.5 + po * 0.3;
    let ut = 9.5 * fat;
    let lt = 11.0 * fat - tuck * 5.0;
    let iu = my - gap_up + (1.0 - press) * 0.5;
    let il = my + gap_dn - tuck * 6.0 * (j * 6.0).min(1.0);
    let dz = round * 9.0;
    let top = iu - ut - round * 1.5;

    glow(
        c,
        proj,
        0.0,
        il + lt + 8.0,
        24.0,
        9.0,
        (96, 50, 78),
        0.5,
        0.0,
    );
    c.set_line_cap_round();
    let lips = hpath_closed(
        proj,
        &[
            Seg::M(-w, corner),
            Seg::Q(-w * 0.55, top + 2.0, -7.0, top),
            Seg::Q(0.0, top + 5.0, 7.0, top),
            Seg::Q(w * 0.55, top + 2.0, w, corner),
            Seg::Q(w * 0.62, il + lt + 1.0, 0.0, il + lt),
            Seg::Q(-w * 0.62, il + lt + 1.0, -w, corner),
        ],
        dz,
    );
    c.fill(&lips, rgb(0x8d2452));
    c.stroke(&lips, rgb(0x3d0b26), 3.0);
    glow(
        c,
        proj,
        0.0,
        il + lt * 0.45,
        w * 0.55,
        lt * 0.55,
        (214, 84, 132),
        0.9,
        dz,
    );
    // inside
    let iw = w * (0.86 - round * 0.12);
    if gap_dn > 1.6 {
        c.save();
        let inner = hpath_closed(
            proj,
            &[
                Seg::M(-iw, corner),
                Seg::Q(-iw * 0.5, iu - 1.0, 0.0, iu),
                Seg::Q(iw * 0.5, iu - 1.0, iw, corner),
                Seg::Q(iw * 0.6, il + 1.0, 0.0, il),
                Seg::Q(-iw * 0.6, il + 1.0, -iw, corner),
            ],
            dz,
        );
        c.fill(&inner, rgb(0x14060f));
        c.clip(&inner);
        if tongue > 0.05 {
            glow(
                c,
                proj,
                0.0,
                mix(il + 5.0, iu + 9.0, tongue * 0.75),
                w * 0.62,
                9.0 + j * 6.0,
                (205, 80, 110),
                (0.5 + tongue).clamp(0.0, 1.0),
                dz,
            );
        }
        if teeth > 0.05 {
            let h = mix(2.0, 8.5, teeth);
            let upper_teeth = hpath_closed(
                proj,
                &[
                    Seg::M(-iw, iu - 5.0),
                    Seg::L(iw, iu - 5.0),
                    Seg::L(iw * 0.86, iu + h - 1.0),
                    Seg::Q(0.0, iu + h + 2.5, -iw * 0.86, iu + h - 1.0),
                ],
                dz - 3.0,
            );
            c.fill(
                &upper_teeth,
                rgba(246, 240, 240, (teeth * 1.3).clamp(0.0, 1.0)),
            );
        }
        if teeth > 0.7 && j < 0.3 && tuck == 0.0 {
            let lower_teeth = hpath_closed(
                proj,
                &[
                    Seg::M(-iw * 0.8, il + 3.0),
                    Seg::L(iw * 0.8, il + 3.0),
                    Seg::L(iw * 0.7, il - 3.5),
                    Seg::L(-iw * 0.7, il - 3.5),
                ],
                dz - 3.0,
            );
            c.fill(&lower_teeth, rgba(214, 204, 212, 0.9));
        }
        c.restore();
    } else {
        let line = hpath(
            proj,
            &[
                Seg::M(-w * 0.95, corner),
                Seg::Q(-w * 0.4, iu + 1.0, 0.0, iu + 1.0),
                Seg::Q(w * 0.4, iu + 1.0, w * 0.95, corner),
            ],
            dz,
        );
        c.stroke(&line, rgb(0x2a0818), 2.6);
    }
    // shine
    glow(
        c,
        proj,
        -5.0,
        il + lt * 0.42,
        17.0 * (1.0 - round * 0.3),
        4.6,
        (255, 236, 246),
        1.0,
        dz,
    );
    glow(
        c,
        proj,
        -6.0,
        top + 4.5,
        9.0,
        3.0,
        (255, 190, 216),
        0.85,
        dz,
    );
    glow(c, proj, 7.0, top + 4.5, 5.0, 2.4, (255, 190, 216), 0.6, dz);
    // corners
    for s in [-1.0f32, 1.0] {
        glow(
            c,
            proj,
            s * (w + 3.0),
            corner,
            6.0,
            6.0,
            (92, 44, 70),
            0.45,
            0.0,
        );
    }
}

fn props(c: &mut Canvas, proj: &Proj, pose: &Pose, smoke: &[Smoke]) {
    let (mx, my) = proj.p(0.0, 70.0, 8.0);
    let q_can = pose.prop_can;
    let q_vape = pose.prop_vape;
    let q_phone = pose.prop_phone;
    if pose.bubble > 0.5 {
        let r = pose.bubble;
        let y = my + r * 0.35;
        c.fill(
            &oval(mx, y, r, r * 0.96, 0.0),
            radial(
                mx - r * 0.35,
                y - r * 0.4,
                1.0,
                mx,
                y,
                r,
                &[
                    (0.0, rgb(0xffe3f1)),
                    (0.3, rgb(0xff9ccb)),
                    (1.0, rgb(0xc94a8c)),
                ],
            ),
        );
    }
    if pose.pop > 0.02 {
        for i in 0..9 {
            let a = i as f32 * 0.7;
            let r = 26.0 + (1.0 - pose.pop) * 34.0;
            bar(
                c,
                mx + a.cos() * r * 0.7,
                my + 14.0 + a.sin() * r * 0.7,
                mx + a.cos() * r,
                my + 14.0 + a.sin() * r,
                rgba(255, 150, 205, pose.pop),
                5.0,
            );
        }
    }
    if q_can > 0.01 {
        let (x, y) = at(
            q_can,
            &[(372.0, 560.0), (292.0, 338.0), (mx + 3.0, my + 5.0)],
        );
        held_(c, x, y, pose.tilt, 70.0, 86.0, 1.0, |c| {
            bar(c, 66.0, 68.0, 66.0, 126.0, skin2(), 34.0);
            bar(c, 65.0, 68.0, 65.0, 125.0, skin(), 28.0);
            let can = rpath_closed(&[
                Seg::M(-8.0, 6.0),
                Seg::L(-14.0, 20.0),
                Seg::L(-14.0, 146.0),
                Seg::L(-7.0, 156.0),
                Seg::L(53.0, 156.0),
                Seg::L(60.0, 146.0),
                Seg::L(60.0, 20.0),
                Seg::L(54.0, 6.0),
            ]);
            c.fill(
                &can,
                linear(
                    -14.0,
                    0.0,
                    60.0,
                    0.0,
                    &[
                        (0.0, rgb(0xb9c0cf)),
                        (0.25, rgb(0xffffff)),
                        (0.6, rgb(0xf1f4fa)),
                        (1.0, rgb(0x8d93a8)),
                    ],
                ),
            );
            c.fill(&oval(23.0, 6.0, 31.0, 7.0, 0.0), rgb(0x9aa1b4));
            c.fill(&oval(23.0, 5.0, 25.0, 4.6, 0.0), rgb(0x5d6478));
            c.fill(&oval(26.0, 5.0, 8.0, 2.4, 0.0), rgb(0xdfe4ee));
            // claw marks
            for (i, h) in [(0.0f32, 40.0f32), (1.0, 52.0), (2.0, 36.0)] {
                let x = 2.0 + i * 13.0;
                let mark = rpath_closed(&[
                    Seg::M(x - 3.0, 32.0),
                    Seg::L(x + 4.0, 29.0),
                    Seg::L(x + 5.0, 32.0 + h * 0.6),
                    Seg::L(x + 1.0, 32.0 + h),
                    Seg::L(x - 2.0, 32.0 + h * 0.55),
                ]);
                c.fill(&mark, rgb(0x7f8aa6));
            }
            for i in 0..4 {
                let extra = if i == 1 || i == 2 { 6.0 } else { 0.0 };
                finger(
                    c,
                    64.0,
                    72.0 + i as f32 * 17.0,
                    37.0 - extra,
                    76.0 + i as f32 * 17.0,
                    14.0,
                );
            }
        });
    }
    if q_vape > 0.01 {
        let (x, y) = at(
            q_vape,
            &[(90.0, 570.0), (172.0, 352.0), (mx - 2.0, my + 4.0)],
        );
        held_(c, x, y, 0.72, -22.0, 74.0, -1.0, |c| {
            bar(c, -28.0, 66.0, -30.0, 100.0, skin2(), 32.0);
            bar(c, -28.0, 66.0, -30.0, 99.0, skin(), 26.0);
            c.fill(&round_rect(-6.0, 0.0, 12.0, 22.0, 4.0), rgb(0x20202c));
            c.fill(
                &round_rect(-16.0, 17.0, 32.0, 98.0, 9.0),
                linear(
                    0.0,
                    17.0,
                    0.0,
                    105.0,
                    &[
                        (0.0, rgb(0xff8fc4)),
                        (0.5, rgb(0xb79bff)),
                        (1.0, rgb(0x6cc4ff)),
                    ],
                ),
            );
            bar(c, 7.0, 27.0, 7.0, 84.0, rgba(255, 255, 255, 0.65), 4.0);
            let l = pose.led;
            let led_color = if l > 0.05 {
                let r = (150.0 + 105.0 * l) as u32;
                let g = (200.0 + 55.0 * l) as u32;
                rgb((r << 16) | (g << 8) | 255)
            } else {
                rgb(0x4a5a86)
            };
            c.fill(&arc(8.0, 101.0, 4.0, 0.0, 7.0), led_color);
            if l > 0.05 {
                c.fill_rect(
                    -18.0,
                    75.0,
                    52.0,
                    52.0,
                    radial(
                        8.0,
                        101.0,
                        0.0,
                        8.0,
                        101.0,
                        26.0,
                        &[
                            (0.0, rgba(160, 215, 255, l * 0.8)),
                            (1.0, rgba(160, 215, 255, 0.0)),
                        ],
                    ),
                );
            }
            finger(c, -28.0, 64.0, -1.0, 60.0, 13.0);
            finger(c, -28.0, 80.0, -2.0, 78.0, 13.0);
            finger(c, -26.0, 96.0, -4.0, 95.0, 12.0);
        });
    }
    if q_phone > 0.01 {
        let (x, y) = at(q_phone, &[(214.0, 560.0), (196.0, 376.0)]);
        held_(c, x, y, 0.05, 88.0, 90.0, 1.0, |c| {
            bar(c, 88.0, 54.0, 88.0, 112.0, skin2(), 32.0);
            bar(c, 87.0, 54.0, 87.0, 111.0, skin(), 26.0);
            c.fill(&round_rect(0.0, 0.0, 84.0, 158.0, 13.0), rgb(0x5e6b92));
            c.fill(&round_rect(3.0, 3.0, 78.0, 152.0, 11.0), rgb(0x191b29));
            c.fill(&round_rect(8.0, 8.0, 34.0, 36.0, 9.0), rgb(0x343a55));
            for (a, b) in [(18.0f32, 18.0f32), (32.0, 18.0), (18.0, 33.0)] {
                c.fill(&arc(a, b, 5.4, 0.0, 7.0), rgb(0x05060a));
                c.fill(&arc(a - 1.4, b - 1.4, 1.8, 0.0, 7.0), rgb(0x9fc6ff));
            }
            let heart = rpath(&[
                Seg::M(42.0, 98.0),
                Seg::C(20.0, 82.0, 30.0, 66.0, 42.0, 77.0),
                Seg::C(54.0, 66.0, 64.0, 82.0, 42.0, 98.0),
            ]);
            c.fill(&heart, rgb(0xeb879d));
            for i in 0..4 {
                let extra = if i == 1 || i == 2 { 5.0 } else { 0.0 };
                finger(
                    c,
                    86.0,
                    58.0 + i as f32 * 17.0,
                    54.0 - extra,
                    60.0 + i as f32 * 17.0,
                    14.0,
                );
            }
        });
    }
    for p in smoke {
        let a = p.a * (p.t * 5.0).min(1.0) * (1.0 - p.t / p.l).max(0.0).powf(1.3);
        if a < 0.01 {
            continue;
        }
        if p.ring {
            let e = oval(p.x, p.y, p.r, p.r * 0.86, 0.0);
            c.stroke(&e, rgba(206, 212, 236, a * 0.45), p.w + 7.0);
            c.stroke(&e, rgba(240, 243, 255, a), p.w);
        } else {
            c.fill_rect(
                p.x - p.r,
                p.y - p.r,
                p.r * 2.0,
                p.r * 2.0,
                radial(
                    p.x,
                    p.y,
                    0.0,
                    p.x,
                    p.y,
                    p.r,
                    &[
                        (0.0, rgba(226, 230, 248, a)),
                        (0.6, rgba(205, 208, 234, a * 0.5)),
                        (1.0, rgba(200, 200, 230, 0.0)),
                    ],
                ),
            );
        }
    }
}

impl Ada {
    /// Port of the demo's `draw()`. Updates the projection, paints the scene
    /// into the 336×372 canvas and leaves the character grid untouched.
    pub(crate) fn draw_scene(&mut self) {
        let t = self.t;
        let jaw = self.pose.m[0] * 15.0;
        let breath = (t * 1.5).sin() * 1.6;
        self.proj.jaw = jaw;
        self.proj.cyaw = self.pose.yaw.cos();
        self.proj.syaw = self.pose.yaw.sin();
        self.proj.cpitch = self.pose.pitch.cos();
        self.proj.spitch = self.pose.pitch.sin();
        self.proj.croll = self.pose.roll.cos();
        self.proj.sroll = self.pose.roll.sin();
        self.proj.cx = 224.0 + self.pose.yaw * 10.0;
        self.proj.cy = 212.0 + breath * 0.7 + self.pose.nod * 5.0;
        let proj = self.proj;

        let c = &mut self.canvas;
        c.set_transform(Transform::from_row(U, 0.0, 0.0, U, 0.0, 0.0));
        c.clear(rgb(0x000000));

        // ring light behind her
        c.fill(
            &arc(224.0, 196.0, 190.0, 0.0, 7.0),
            radial(
                224.0,
                196.0,
                60.0,
                224.0,
                196.0,
                190.0,
                &[(0.0, rgb(0x8a4f80)), (1.0, rgb(0x5c3563))],
            ),
        );
        c.stroke(&arc(224.0, 196.0, 182.0, 0.0, 7.0), rgb(0x7d3f72), 26.0);
        c.stroke(&arc(224.0, 196.0, 182.0, 0.0, 7.0), rgb(0xffd9ec), 13.0);

        let sway = |x: f32| {
            (t * 0.9 + x).sin() * 2.5 - self.pose.yaw * 16.0
                + (self.pose.lag - self.pose.yaw) * 95.0
        };

        // hair behind
        let mut pb = PathBuilder::new();
        pb.move_to(224.0, 48.0);
        pb.cubic_to(112.0, 40.0, 104.0, 120.0, 92.0, 200.0);
        pb.cubic_to(80.0, 280.0, 40.0, 330.0, 58.0, 400.0);
        pb.cubic_to(66.0, 440.0, 40.0, 460.0, 44.0, 500.0);
        pb.line_to(404.0, 500.0);
        pb.cubic_to(408.0, 460.0, 382.0, 440.0, 390.0, 400.0);
        pb.cubic_to(408.0, 330.0, 368.0, 280.0, 356.0, 200.0);
        pb.cubic_to(344.0, 120.0, 336.0, 40.0, 224.0, 48.0);
        c.fill(&finish(pb), rgb(0x06060a));
        for h in &self.back {
            let x = h.x;
            let v = sway(h.p);
            let mut pb = PathBuilder::new();
            pb.move_to(proj.cx + x * 70.0, 90.0);
            pb.cubic_to(
                proj.cx + x * 138.0,
                140.0,
                proj.cx + x * 118.0,
                220.0,
                proj.cx + x * 150.0 + v,
                290.0,
            );
            pb.cubic_to(
                224.0 + x * 184.0 + v,
                350.0,
                224.0 + x * 126.0 + v * 1.4,
                400.0,
                224.0 + x * (168.0 + h.l * 12.0) + v * 1.6,
                500.0,
            );
            c.stroke(&finish(pb), h.c, h.w);
        }

        // shoulders, dress, neck
        let b = breath;
        let mut pb = PathBuilder::new();
        pb.move_to(30.0, 500.0);
        pb.cubic_to(50.0, 430.0 - b, 120.0, 414.0 - b, 184.0, 396.0 - b);
        pb.line_to(264.0, 396.0 - b);
        pb.cubic_to(328.0, 414.0 - b, 398.0, 430.0 - b, 418.0, 500.0);
        c.fill(&finish(pb), rgb(0x3a2f55));

        let mut pb = PathBuilder::new();
        pb.move_to(182.0, 300.0);
        pb.quad_to(188.0, 370.0, 172.0, 402.0 - b);
        pb.quad_to(224.0, 476.0 - b, 276.0, 402.0 - b);
        pb.quad_to(260.0, 370.0, 266.0, 300.0);
        c.fill(
            &finish(pb),
            linear(
                180.0,
                0.0,
                270.0,
                0.0,
                &[
                    (0.0, rgb(0xc9a6b2)),
                    (0.45, rgb(0xb48e9f)),
                    (1.0, rgb(0x664762)),
                ],
            ),
        );

        c.save();
        c.clip(&rect(160.0, 300.0, 130.0, 130.0));
        let jy = proj.cy + 104.0 + jaw;
        c.fill(
            &oval(proj.cx + 6.0, jy, 66.0, 34.0, 0.0),
            rgba(52, 28, 58, 0.72),
        );
        c.restore();

        c.set_line_cap_round();
        let mut pb = PathBuilder::new();
        pb.move_to(172.0, 402.0 - b);
        pb.quad_to(224.0, 478.0 - b, 276.0, 402.0 - b);
        c.stroke(&finish(pb), rgb(0x8f78c4), 5.0);
        for i in 1..9 {
            let t = i as f32 / 9.0;
            let x = (1.0 - t).powi(2) * 172.0 + 2.0 * t * (1.0 - t) * 224.0 + t * t * 276.0;
            let y = (1.0 - t).powi(2) * 402.0 + 2.0 * t * (1.0 - t) * 478.0 + t * t * 402.0 - b;
            c.stroke(&arc(x, y + 6.0, 5.0, 0.0, 7.0), rgb(0xc9b6f2), 2.0);
        }
        // choker
        let mut pb = PathBuilder::new();
        pb.move_to(186.0, 368.0 - b * 0.6);
        pb.quad_to(224.0, 388.0 - b * 0.6, 263.0, 368.0 - b * 0.6);
        c.stroke(&finish(pb), rgb(0x0c0812), 13.0);
        c.stroke(
            &arc(225.0, 383.0 - b * 0.6, 8.0, 0.0, 7.0),
            rgb(0xf3ecff),
            4.0,
        );
        let mut pb = PathBuilder::new();
        pb.move_to(178.0, 392.0 - b);
        pb.quad_to(224.0, 444.0 - b, 270.0, 392.0 - b);
        c.stroke(&finish(pb), rgb(0xd9cfe8), 2.6);
        let mut pb = PathBuilder::new();
        pb.move_to(224.0, 418.0 - b);
        pb.line_to(224.0, 446.0 - b);
        pb.move_to(215.0, 427.0 - b);
        pb.line_to(233.0, 427.0 - b);
        c.stroke(&finish(pb), rgb(0xfbf6ff), 4.4);
        for q in [-1.0f32, 1.0] {
            let (a, cc) = proj.p(q * 85.0, 64.0, -30.0);
            let e = oval(a + q * 3.0, cc + 6.0, 15.0, 21.0, 0.0);
            c.stroke(&e, rgb(0x5d5470), 7.0);
            c.stroke(&e, rgb(0xf3ecff), 3.6);
        }

        // face
        let face = hpath(
            &proj,
            &[
                Seg::M(-82.0, -40.0),
                Seg::C(-87.0, 6.0, -80.0, 38.0, -62.0, 68.0 + jaw * 0.4),
                Seg::C(
                    -46.0,
                    94.0 + jaw * 0.9,
                    -20.0,
                    119.0 + jaw,
                    0.0,
                    120.0 + jaw,
                ),
                Seg::C(
                    20.0,
                    119.0 + jaw,
                    46.0,
                    94.0 + jaw * 0.9,
                    62.0,
                    68.0 + jaw * 0.4,
                ),
                Seg::C(80.0, 38.0, 87.0, 6.0, 82.0, -40.0),
                Seg::C(78.0, -100.0, 40.0, -122.0, 0.0, -122.0),
                Seg::C(-40.0, -122.0, -78.0, -100.0, -82.0, -40.0),
            ],
            0.0,
        );
        let (lx, ly) = proj.p(-26.0, -10.0, 0.0);
        c.fill(
            &face,
            radial(
                lx,
                ly,
                10.0,
                lx,
                ly,
                150.0,
                &[
                    (0.0, rgb(0xffe9e4)),
                    (0.45, rgb(0xf1cfcf)),
                    (0.8, rgb(0xc095a5)),
                    (1.0, rgb(0x80597a)),
                ],
            ),
        );
        c.save();
        c.clip(&face);
        glow(c, &proj, 78.0, 30.0, 46.0, 120.0, (84, 50, 92), 0.75, 0.0);
        glow(c, &proj, -88.0, 50.0, 26.0, 90.0, (120, 80, 112), 0.5, 0.0);
        for q in [-1.0f32, 1.0] {
            // contour, blush, highlighter
            glow(
                c,
                &proj,
                q * 66.0,
                54.0,
                26.0,
                30.0,
                (112, 58, 86),
                0.75,
                0.0,
            );
            glow(
                c,
                &proj,
                q * 60.0,
                30.0,
                25.0,
                12.0,
                (232, 104, 134),
                0.5,
                0.0,
            );
            glow(
                c,
                &proj,
                q * 54.0,
                27.0,
                17.0,
                8.0,
                (255, 248, 252),
                0.6,
                0.0,
            );
        }
        glow(c, &proj, 0.0, -104.0, 84.0, 22.0, (112, 70, 104), 0.6, 0.0);
        glow(c, &proj, 0.0, -52.0, 26.0, 30.0, (255, 248, 248), 0.5, 0.0);
        glow(
            c,
            &proj,
            0.0,
            112.0 + jaw,
            34.0,
            9.0,
            (120, 76, 104),
            0.4,
            0.0,
        );
        glow(
            c,
            &proj,
            0.0,
            102.0 + jaw,
            13.0,
            8.0,
            (255, 244, 248),
            0.5,
            0.0,
        );
        // nose
        glow(c, &proj, 12.0, 20.0, 12.0, 34.0, (140, 88, 112), 0.55, 0.0);
        glow(c, &proj, -3.0, 14.0, 6.0, 34.0, (255, 250, 246), 0.7, 8.0);
        glow(c, &proj, 0.0, 42.0, 19.0, 7.0, (150, 90, 112), 0.45, 8.0);
        glow(c, &proj, -3.0, 35.0, 8.0, 7.0, (255, 252, 250), 0.95, 14.0);
        for s in [-1.0f32, 1.0] {
            glow(c, &proj, s * 8.0, 45.0, 5.2, 3.4, (60, 20, 44), 0.95, 10.0);
        }
        glow(c, &proj, 0.0, 57.0, 5.0, 8.0, (170, 115, 135), 0.4, 0.0);
        // septum ring
        {
            let (a, cc) = proj.p(0.0, 49.0, 10.0);
            c.stroke(&arc(a, cc, 6.4, 0.05 * PI, 0.95 * PI), rgb(0x4a3048), 6.5);
            c.stroke(&arc(a, cc, 6.4, 0.0, PI), rgb(0xffffff), 4.0);
        }
        // beauty mark
        {
            let (a, cc) = proj.p(33.0, 54.0, 0.0);
            c.fill(&arc(a, cc, 2.7, 0.0, 7.0), rgb(0x2a0f22));
        }
        eye(c, &proj, &self.pose, -1.0);
        eye(c, &proj, &self.pose, 1.0);
        mouth(c, &proj, &self.pose);
        if self.pose.prop_phone > 0.05 {
            glow(
                c,
                &proj,
                0.0,
                88.0,
                80.0,
                60.0,
                (130, 180, 255),
                0.3 * self.pose.prop_phone,
                0.0,
            );
        }
        c.restore();

        // middle part, swept off the face
        for q in [-1.0f32, 1.0] {
            let p = hpath_closed(
                &proj,
                &[
                    Seg::M(0.0, -142.0),
                    Seg::C(q * 56.0, -142.0, q * 98.0, -108.0, q * 92.0, -10.0),
                    Seg::L(q * 90.0, 40.0),
                    Seg::C(q * 90.0, -24.0, q * 70.0, -92.0, 0.0, -101.0),
                ],
                6.0,
            );
            c.fill(&p, rgb(0x08080d));
        }
        for h in &self.part {
            let q = h.s;
            let k = h.i;
            let w = sway(h.p) * 0.25;
            let p = hpath(
                &proj,
                &[
                    Seg::M(q * 1.5, -104.0 - k * 37.0),
                    Seg::C(
                        q * (46.0 + k * 12.0),
                        -98.0 - k * 42.0,
                        q * (78.0 + k * 16.0),
                        -62.0 - k * 36.0,
                        q * (80.0 + k * 14.0) + w,
                        36.0,
                    ),
                ],
                8.0,
            );
            c.stroke(&p, h.c, h.w);
        }
        for q in [-1.0f32, 1.0] {
            let p = hpath(
                &proj,
                &[
                    Seg::M(q * 22.0, -128.0),
                    Seg::Q(q * 62.0, -122.0, q * 84.0, -76.0),
                ],
                14.0,
            );
            c.stroke(&p, rgba(150, 176, 222, 0.8), 7.0);
            let p = hpath(
                &proj,
                &[
                    Seg::M(q * 34.0, -112.0),
                    Seg::Q(q * 62.0, -104.0, q * 78.0, -70.0),
                ],
                14.0,
            );
            c.stroke(&p, rgba(96, 118, 164, 0.55), 4.0);
        }
        // side locks in front
        for k in &self.locks {
            let s = k.s;
            let o = k.i * 24.0;
            let (a, cc) = proj.p(s * (70.0 + o * 0.8), -84.0 + o * 0.5, 4.0);
            let (d, e) = proj.p(s * (77.0 + o * 0.9), 42.0, 2.0);
            let w = sway(k.p + s);
            let x = 224.0 + s * (100.0 + o * 1.7);
            let mut pb = PathBuilder::new();
            pb.move_to(a, cc);
            pb.cubic_to(
                d + s * 12.0,
                cc + 50.0,
                d + s * 2.0,
                e - 30.0,
                d + s * 7.0 + w * 0.3,
                e + 30.0,
            );
            pb.cubic_to(
                d + s * 12.0 + w * 0.5,
                e + 80.0,
                x + s * 20.0 + w * 0.7,
                e + 92.0,
                x + s * 8.0 + w,
                e + 142.0,
            );
            pb.cubic_to(
                x - s * 2.0 + w,
                e + 178.0,
                x + s * 20.0 + w,
                452.0,
                x + s * 4.0 + w * 1.2,
                498.0,
            );
            c.stroke(&finish(pb), k.c, 5.4);
        }

        props(c, &proj, &self.pose, &self.smoke);
    }
}
