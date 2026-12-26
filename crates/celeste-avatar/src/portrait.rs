//! The Ada talking portrait: simulation state, speech follower and character
//! grid rasterizer.
//!
//! This module is deliberately free of Bevy so it can be tested and rendered
//! headlessly. `draw.rs` contains the scene painter; this file owns the pose,
//! idle/mood state machines, the phoneme plan clock and the 112×62 character
//! grid that turns the painted scene into the final 896×992 image.

use crate::canvas::{Canvas, rgb};
use crate::speech::{self, Plan};
use std::sync::OnceLock;

pub const COLS: usize = 112;
pub const ROWS: usize = 62;
pub const CW: usize = 8;
pub const CH: usize = 16;
pub const SX: usize = 3;
pub const SY: usize = 6;
pub const VIEW_W: usize = COLS * CW; // 896
pub const VIEW_H: usize = ROWS * CH; // 992
pub const SCENE_W: u32 = (COLS * SX) as u32; // 336
pub const SCENE_H: u32 = (ROWS * SY) as u32; // 372
pub(crate) const U: f32 = SCENE_W as f32 / 448.0; // scene is 448 x 496 units
pub const SCENE_UNITS_W: f32 = 448.0;
pub const SCENE_UNITS_H: f32 = 496.0;

// ---- mouth shapes ----
// jaw, wide, round, press, tuck (lip under teeth), teeth, tongue

pub fn shape(name: &str) -> [f32; 7] {
    speech::shape(name)
}

// ---- moods ----
// smile, brow lift, brow tilt, lids, head tilt, pout

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mood {
    Smize,
    Pout,
    Warm,
    Unbothered,
    Sad,
    Shook,
}

impl Mood {
    pub const ALL: [Mood; 6] = [
        Mood::Smize,
        Mood::Pout,
        Mood::Warm,
        Mood::Unbothered,
        Mood::Sad,
        Mood::Shook,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Mood::Smize => "Smize",
            Mood::Pout => "Pout",
            Mood::Warm => "Warm",
            Mood::Unbothered => "Unbothered",
            Mood::Sad => "Sad",
            Mood::Shook => "Shook",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.name() == name)
    }

    pub fn params(self) -> [f32; 6] {
        match self {
            Mood::Smize => [0.38, 0.3, 0.0, 0.80, 0.07, 0.2],
            Mood::Pout => [-0.05, 0.3, 0.35, 0.86, 0.09, 1.0],
            Mood::Warm => [1.0, 0.4, 0.2, 0.84, 0.06, 0.0],
            Mood::Unbothered => [-0.1, 0.1, -0.15, 0.56, -0.05, 0.35],
            Mood::Sad => [-1.0, 0.35, 1.3, 0.66, 0.08, 0.2],
            Mood::Shook => [0.05, 1.4, 0.2, 1.15, 0.0, 0.0],
        }
    }
}

// ---- held mouth shapes (the demo's "Hold a mouth shape" buttons) ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    PP,
    FF,
    TH,
    SS,
    CH,
    EE,
    EH,
    AA,
    OH,
    OO,
}

impl Shape {
    pub const ALL: [Shape; 10] = [
        Shape::PP,
        Shape::FF,
        Shape::TH,
        Shape::SS,
        Shape::CH,
        Shape::EE,
        Shape::EH,
        Shape::AA,
        Shape::OH,
        Shape::OO,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Shape::PP => "PP",
            Shape::FF => "FF",
            Shape::TH => "TH",
            Shape::SS => "SS",
            Shape::CH => "CH",
            Shape::EE => "EE",
            Shape::EH => "EH",
            Shape::AA => "AA",
            Shape::OH => "OH",
            Shape::OO => "OO",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Shape::PP => "m b p",
            Shape::FF => "f v",
            Shape::TH => "th",
            Shape::SS => "s z",
            Shape::CH => "sh ch",
            Shape::EE => "ee",
            Shape::EH => "eh",
            Shape::AA => "ah",
            Shape::OH => "oh",
            Shape::OO => "oo",
        }
    }

    pub fn params(self) -> [f32; 7] {
        shape(self.name())
    }
}

// ---- idles ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleKind {
    Sip,
    Vape,
    Phone,
    EyeRoll,
    HairFlip,
    Gum,
}

impl IdleKind {
    pub const ALL: [IdleKind; 6] = [
        IdleKind::Sip,
        IdleKind::Vape,
        IdleKind::Phone,
        IdleKind::EyeRoll,
        IdleKind::HairFlip,
        IdleKind::Gum,
    ];

    pub fn name(self) -> &'static str {
        match self {
            IdleKind::Sip => "Sip",
            IdleKind::Vape => "Vape",
            IdleKind::Phone => "Phone",
            IdleKind::EyeRoll => "Eye roll",
            IdleKind::HairFlip => "Hair flip",
            IdleKind::Gum => "Gum",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name() == name)
    }

    pub fn len(self) -> f32 {
        match self {
            IdleKind::Sip => 6.6,
            IdleKind::Vape => 8.6,
            IdleKind::Phone => 9.0,
            IdleKind::EyeRoll => 3.2,
            IdleKind::HairFlip => 3.0,
            IdleKind::Gum => 6.2,
        }
    }
}

const LIPS: [f32; 7] = [0.09, -0.2, 0.55, 0.0, 0.0, 0.0, 0.0];

/// Eased keyframes: `k(t, [(time, value), ...])`.
fn k(t: f32, frames: &[(f32, f32)]) -> f32 {
    if t <= frames[0].0 {
        return frames[0].1;
    }
    for i in 1..frames.len() {
        if t < frames[i].0 {
            let u = (t - frames[i - 1].0) / (frames[i].0 - frames[i - 1].0);
            return mix(frames[i - 1].1, frames[i].1, u * u * (3.0 - 2.0 * u));
        }
    }
    frames[frames.len() - 1].1
}

#[inline]
pub(crate) fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[inline]
fn clamp(v: f32, a: f32, b: f32) -> f32 {
    v.max(a).min(b)
}

/// What one idle frame asks the pose to do. Missing values fall back to the
/// same defaults as the original's `o.field || default` / `??`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct IdleOut {
    pub can: f32,
    pub vape: f32,
    pub phone: f32,
    pub tilt: Option<f32>,
    pub led: f32,
    pub pitch: Option<f32>,
    pub lid: Option<f32>,
    pub gy: Option<f32>,
    pub gx: Option<f32>,
    pub yaw: Option<f32>,
    pub m: Option<[f32; 7]>,
    pub smile: f32,
    pub blow: bool,
    pub brow: f32,
    pub roll: f32,
    pub pout: f32,
    pub fast: bool,
    pub bubble: f32,
}

fn idle_out(kind: IdleKind, t: f32, rings: bool) -> IdleOut {
    let mut o = IdleOut::default();
    match kind {
        IdleKind::Sip => {
            o.can = k(
                t,
                &[
                    (0.0, 0.0),
                    (0.9, 0.5),
                    (1.6, 0.5),
                    (2.2, 1.0),
                    (4.0, 1.0),
                    (4.6, 0.5),
                    (5.2, 0.5),
                    (6.2, 0.0),
                ],
            );
            o.tilt = Some(k(
                t,
                &[
                    (1.5, -0.1),
                    (2.2, -0.62),
                    (2.7, -1.02),
                    (3.8, -1.08),
                    (4.5, -0.1),
                ],
            ));
            o.pitch = Some(k(t, &[(1.8, 0.0), (2.6, 0.17), (3.8, 0.19), (4.5, 0.0)]));
            o.lid = Some(k(t, &[(2.0, 1.0), (2.6, 0.35), (3.9, 0.3), (4.4, 1.0)]));
            o.gy = Some(if t < 1.6 { 1.0 } else { 0.0 });
            o.gx = Some(if t < 1.6 { 0.5 } else { 0.0 });
            o.m = if t > 1.9 && t < 4.1 {
                Some(LIPS)
            } else if t > 4.3 && t < 5.0 {
                Some(shape("PP"))
            } else {
                None
            };
            o.smile = k(t, &[(4.8, 0.0), (5.3, 0.5), (6.6, 0.0)]);
            o.yaw = Some(k(t, &[(1.6, 0.0), (2.2, -0.08), (4.2, -0.08), (4.8, 0.0)]));
        }
        IdleKind::Vape => {
            o.vape = k(
                t,
                &[
                    (0.0, 0.0),
                    (0.8, 0.5),
                    (1.0, 0.5),
                    (1.5, 1.0),
                    (3.0, 1.0),
                    (3.5, 0.42),
                    (7.4, 0.42),
                    (8.2, 0.0),
                ],
            );
            o.led = k(t, &[(1.5, 0.0), (1.7, 1.0), (2.9, 1.0), (3.1, 0.0)]);
            o.pitch = Some(k(t, &[(3.0, 0.0), (3.8, 0.13), (6.0, 0.13), (7.0, 0.0)]));
            o.lid = Some(k(
                t,
                &[
                    (1.4, 1.0),
                    (2.0, 0.62),
                    (3.6, 0.7),
                    (4.2, 0.5),
                    (6.0, 0.55),
                    (6.8, 1.0),
                ],
            ));
            let y = if rings { 0.0 } else { 0.14 };
            o.yaw = Some(k(t, &[(3.2, 0.0), (4.0, y), (6.0, y), (7.0, 0.0)]));
            o.m = if t > 1.4 && t < 3.0 {
                Some(LIPS)
            } else if (3.0..3.7).contains(&t) {
                Some(shape("PP"))
            } else if (3.7..6.0).contains(&t) {
                if rings {
                    Some([
                        if t % 0.8 < 0.4 { 0.34 } else { 0.2 },
                        -0.35,
                        1.0,
                        0.0,
                        0.0,
                        0.0,
                        0.0,
                    ])
                } else {
                    Some([0.2, -0.25, 0.95, 0.0, 0.0, 0.0, 0.0])
                }
            } else {
                None
            };
            o.smile = k(t, &[(6.2, 0.0), (6.8, 0.5), (8.4, 0.0)]);
            o.blow = t > 3.8 && t < 5.9;
        }
        IdleKind::Phone => {
            o.phone = k(t, &[(0.0, 0.0), (0.9, 1.0), (7.8, 1.0), (8.7, 0.0)]);
            o.pitch = Some(k(t, &[(0.4, 0.0), (1.2, -0.15), (7.6, -0.15), (8.4, 0.0)]));
            let on = t > 0.5 && t < 7.7;
            o.gy = Some(if on { 1.35 } else { 0.0 });
            o.gx = Some(if on { (t * 5.5).sin() * 0.28 } else { 0.0 });
            o.lid = Some(k(t, &[(0.4, 1.0), (1.0, 0.86), (7.7, 0.86), (8.2, 1.0)]));
            o.smile = k(t, &[(3.4, 0.0), (4.0, 0.8), (5.6, 0.8), (6.4, 0.0)]);
            o.brow = k(t, &[(5.8, 0.0), (6.1, 1.6), (7.2, 1.4), (7.8, 0.0)]);
            o.roll = k(t, &[(1.0, 0.0), (2.0, -0.07), (7.5, -0.07), (8.4, 0.0)]);
            o.pout = k(t, &[(6.0, 0.0), (6.4, 0.6), (7.6, 0.0)]);
        }
        IdleKind::EyeRoll => {
            o.gx = Some(k(
                t,
                &[
                    (0.0, 0.0),
                    (0.35, -1.1),
                    (1.0, 0.0),
                    (1.6, 1.15),
                    (2.2, 0.0),
                ],
            ));
            o.gy = Some(k(
                t,
                &[
                    (0.0, 0.0),
                    (0.4, -0.7),
                    (1.0, -2.0),
                    (1.6, -0.9),
                    (2.2, 0.1),
                ],
            ));
            o.lid = Some(k(
                t,
                &[(0.0, 1.0), (0.5, 1.2), (1.6, 1.1), (2.1, 0.55), (3.1, 1.0)],
            ));
            o.brow = k(t, &[(0.1, 0.0), (0.8, 1.3), (1.8, 0.0)]);
            o.roll = k(t, &[(0.3, 0.0), (1.3, 0.1), (2.6, 0.0)]);
            o.pitch = Some(k(t, &[(0.3, 0.0), (1.1, 0.08), (2.1, -0.05), (3.0, 0.0)]));
            o.smile = k(t, &[(0.4, 0.0), (1.0, -0.6), (2.4, -0.4), (3.1, 0.0)]);
            o.m = if t > 2.1 && t < 2.6 {
                Some([0.16, -0.1, 0.3, 0.0, 0.0, 0.2, 0.0])
            } else {
                None
            };
        }
        IdleKind::HairFlip => {
            o.yaw = Some(k(
                t,
                &[
                    (0.0, 0.0),
                    (0.45, 0.46),
                    (0.85, -0.5),
                    (1.5, -0.3),
                    (2.6, 0.0),
                ],
            ));
            o.pitch = Some(k(t, &[(0.4, 0.0), (0.8, 0.13), (1.8, 0.05), (2.6, 0.0)]));
            o.roll = k(t, &[(0.0, 0.0), (0.45, 0.08), (0.9, -0.12), (2.4, 0.0)]);
            o.lid = Some(k(
                t,
                &[(0.1, 1.0), (0.5, 0.15), (0.9, 0.2), (1.4, 0.75), (2.6, 1.0)],
            ));
            o.gx = Some(if t > 0.9 && t < 2.2 { 0.8 } else { 0.0 });
            o.smile = k(t, &[(1.0, 0.0), (1.5, 0.6), (2.9, 0.0)]);
            o.fast = true;
        }
        IdleKind::Gum => {
            o.m = Some(if t < 2.4 || (t > 5.1 && t < 5.8) {
                [
                    0.12 + 0.1 * (t * 9.5).sin(),
                    0.1 * (t * 4.7).sin(),
                    0.15,
                    if t % 0.66 < 0.2 { 0.5 } else { 0.0 },
                    0.0,
                    0.2,
                    0.0,
                ]
            } else if t < 4.55 {
                [0.12, -0.35, 0.9, 0.0, 0.0, 0.0, 0.0]
            } else if t < 4.8 {
                shape("EH")
            } else {
                shape("PP")
            });
            o.bubble = k(t, &[(2.5, 0.0), (3.4, 24.0), (4.4, 47.0), (4.55, 49.0)])
                * if t < 4.55 { 1.0 } else { 0.0 };
            o.brow = k(t, &[(2.6, 0.0), (4.2, 1.3), (4.6, 1.6), (5.2, 0.0)]);
            o.gy = Some(if t > 2.8 && t < 4.5 { 0.9 } else { 0.0 });
            o.smile = k(t, &[(4.8, 0.0), (5.3, 0.6), (6.1, 0.0)]);
            o.lid = Some(k(t, &[(4.5, 1.0), (4.58, 0.2), (4.9, 1.0)]));
        }
    }
    o
}

// ---- pose and projection ----

#[derive(Clone, Debug)]
pub struct Pose {
    pub m: [f32; 7],
    pub e: [f32; 6],
    pub yaw: f32,
    pub pitch: f32,
    pub roll: f32,
    pub gx: f32,
    pub gy: f32,
    pub blink: f32,
    pub nod: f32,
    pub brow: f32,
    pub prop_can: f32,
    pub prop_vape: f32,
    pub prop_phone: f32,
    pub tilt: f32,
    pub led: f32,
    pub bubble: f32,
    pub pop: f32,
    pub lag: f32,
    pub lid_mul: f32,
    pub beat: f32,
    pub side: f32,
}

impl Default for Pose {
    fn default() -> Self {
        Self {
            m: shape("rest"),
            e: Mood::Smize.params(),
            yaw: 0.0,
            pitch: 0.0,
            roll: 0.0,
            gx: 0.0,
            gy: 0.0,
            blink: 0.0,
            nod: 0.0,
            brow: 0.0,
            prop_can: 0.0,
            prop_vape: 0.0,
            prop_phone: 0.0,
            tilt: -0.1,
            led: 0.0,
            bubble: 0.0,
            pop: 0.0,
            lag: 0.0,
            lid_mul: 1.0,
            beat: 0.0,
            side: 0.0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Aim {
    gx: f32,
    gy: f32,
    hx: f32,
    hy: f32,
    next: f32,
    mouse: f32,
    mx: f32,
    my: f32,
}

/// Projection state shared between the simulation and the painter. It is
/// updated at the start of every `draw`, and `idle_now` uses the previous
/// frame's values for smoke emission, exactly like the JS demo.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Proj {
    pub cx: f32,
    pub cy: f32,
    pub cyaw: f32,
    pub syaw: f32,
    pub cpitch: f32,
    pub spitch: f32,
    pub croll: f32,
    pub sroll: f32,
    pub jaw: f32,
}

impl Default for Proj {
    fn default() -> Self {
        Self {
            cx: 224.0,
            cy: 218.0,
            cyaw: 1.0,
            syaw: 0.0,
            cpitch: 1.0,
            spitch: 0.0,
            croll: 1.0,
            sroll: 0.0,
            jaw: 0.0,
        }
    }
}

impl Proj {
    /// Project a point on the head: x, y are from between the eyes, dz lifts it
    /// off the surface.
    pub fn p(&self, x: f32, y: f32, dz: f32) -> (f32, f32) {
        let e = 1.0 - (x / 104.0).powi(2) - ((y + 8.0) / 150.0).powi(2);
        let z = 62.0 * e.max(0.0).sqrt() + dz;
        let xx = x * self.cyaw + z * self.syaw;
        let z1 = z * self.cyaw - x * self.syaw;
        let yy = y * self.cpitch - z1 * self.spitch;
        (
            self.cx + xx * self.croll - yy * self.sroll,
            self.cy + xx * self.sroll + yy * self.croll,
        )
    }
}

// ---- hair ----

#[derive(Clone, Copy)]
pub(crate) struct HairBack {
    pub x: f32,
    pub c: tiny_skia::Color,
    pub w: f32,
    pub p: f32,
    pub l: f32,
}

#[derive(Clone, Copy)]
pub(crate) struct HairPart {
    pub s: f32,
    pub i: f32,
    pub c: tiny_skia::Color,
    pub w: f32,
    pub p: f32,
}

#[derive(Clone, Copy)]
pub(crate) struct HairLock {
    pub s: f32,
    pub i: f32,
    pub c: tiny_skia::Color,
    pub p: f32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Smoke {
    pub ring: bool,
    pub x: f32,
    pub y: f32,
    pub vx: f32,
    pub vy: f32,
    pub r: f32,
    pub g: f32,
    pub w: f32,
    pub a: f32,
    pub t: f32,
    pub l: f32,
}

/// Small deterministic PRNG (xorshift64*) for the runtime's `Math.random()`
/// replacements: grain shimmer, glances, blinks, idle choice and smoke.
pub(crate) struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    pub fn next_f32(&mut self) -> f32 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        let v = x.wrapping_mul(0x2545_F491_4CE4_E5B9);
        ((v >> 40) as f32) / ((1u32 << 24) as f32)
    }
}

/// The original seeds the hair with a tiny LCG so every load looks the same.
struct HairRng(i64);

impl HairRng {
    fn next(&mut self) -> f32 {
        self.0 = (self.0 * 16807) % 2_147_483_647;
        self.0 as f32 / 2_147_483_647.0
    }
}

const HAIR_HEX: [u32; 6] = [0x07070c, 0x0c0d15, 0x12141f, 0x050509, 0x1d2233, 0x39435c];

fn make_hair() -> (Vec<HairBack>, Vec<HairPart>, Vec<HairLock>) {
    let mut r = HairRng(7);
    let hair = |i: usize| rgb(HAIR_HEX[i]);
    let mut back = Vec::with_capacity(84);
    for _ in 0..84 {
        let x = r.next() * 2.0 - 1.0;
        let c = hair((r.next() * 6.0) as usize);
        let w = 2.0 + r.next() * 4.0;
        let p = r.next() * 6.0;
        let l = r.next();
        back.push(HairBack { x, c, w, p, l });
    }
    let part_colors = [0x2a3247, 0x161a28, 0x39435c];
    let part_idx = [1usize, 2, 0, 2, 4, 1, 5, 2];
    let mut part = Vec::with_capacity(60);
    for s in [-1.0f32, 1.0] {
        for i in 0..30 {
            let c = if i < 3 {
                rgb(part_colors[i])
            } else {
                hair(part_idx[i % 8])
            };
            let w = 3.6 + r.next() * 2.4;
            let p = r.next() * 3.0;
            part.push(HairPart {
                s,
                i: i as f32 / 29.0,
                c,
                w,
                p,
            });
        }
    }
    let lock_colors = [0x1d2233, 0x46526f, 0x161a28];
    let lock_idx = [0usize, 2, 1, 4, 3, 2, 5];
    let mut locks = Vec::with_capacity(26);
    for s in [-1.0f32, 1.0] {
        for i in 0..13 {
            let c = if i < 3 {
                rgb(lock_colors[i])
            } else {
                hair(lock_idx[i % 7])
            };
            let p = r.next() * 3.0;
            locks.push(HairLock {
                s,
                i: i as f32 / 12.0,
                c,
                p,
            });
        }
    }
    (back, part, locks)
}

// ---- speech ----

/// A live (or silently mouthed) line. `now` is the plan clock in seconds;
/// the mouth and caption are both derived from it.
pub struct Talk {
    pub response_id: u64,
    pub text: String,
    pub plan: Plan,
    pub now: f32,
    pub word: i32,
    pub word_at: f32,
    pub free: bool,
    pub live: bool,
    pub silent: bool,
    started_at: f32,
    energy: f32,
    peak: f32,
}

impl Talk {
    fn new(response_id: u64, text: &str, silent: bool, now: f32) -> Self {
        let text = text.to_owned();
        let plan = speech::plan(&text);
        Self {
            response_id,
            text,
            plan,
            now,
            word: -1,
            word_at: 0.0,
            free: true,
            live: true,
            silent,
            started_at: now,
            energy: 0.0,
            peak: 0.02,
        }
    }

    fn set_text(&mut self, text: &str) {
        if self.text == text {
            return;
        }
        self.text = text.to_owned();
        self.plan = speech::plan(&self.text);
    }
}

/// Caption slices around the word currently being spoken.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caption {
    pub before: String,
    pub current: String,
    pub after: String,
}

// ---- character masks ----

fn block_mask(level: usize) -> [f32; CW * CH] {
    let mut m = [0.0f32; CW * CH];
    for y in 0..CH {
        for x in 0..CW {
            let v = match level {
                0 => 0.0,
                1 => {
                    let on = y % 2 == 0
                        && ((x + if y % 4 != 0 { 2 } else { 0 }) % 4 == 0
                            || (x + if y % 4 != 0 { 2 } else { 0 }) % 4 == 1);
                    if on { 1.0 } else { 0.0 }
                }
                2 => {
                    if (x + y) % 2 != 0 {
                        1.0
                    } else {
                        0.0
                    }
                }
                3 => {
                    let off = y % 2 == 0 && (x + if y % 4 != 0 { 2 } else { 0 }) % 4 == 0;
                    if off { 0.0 } else { 1.0 }
                }
                _ => 1.0,
            };
            m[y * CW + x] = v;
        }
    }
    m
}

fn masks() -> &'static [[f32; CW * CH]; 5] {
    static MASKS: OnceLock<[[f32; CW * CH]; 5]> = OnceLock::new();
    MASKS.get_or_init(|| {
        [
            block_mask(0),
            block_mask(1),
            block_mask(2),
            block_mask(3),
            block_mask(4),
        ]
    })
}

// ---- the avatar ----

pub struct Ada {
    pub pose: Pose,
    pub mood: Mood,
    pub held: Option<Shape>,
    pub auto: bool,
    pub idle: Option<IdleKind>,
    pub rings: bool,
    pub last_idle: Option<IdleKind>,
    idle_t: f32,
    idle_rings: bool,
    aim: Aim,
    next_blink: f32,
    blink_t: f32,
    last_word: i32,
    pub(crate) t: f32,
    pub(crate) proj: Proj,
    pub(crate) back: Vec<HairBack>,
    pub(crate) part: Vec<HairPart>,
    pub(crate) locks: Vec<HairLock>,
    grain: Vec<f32>,
    rng: Rng,
    pub(crate) smoke: Vec<Smoke>,
    emit: f32,
    next_idle: f32,
    talk: Option<Talk>,
    pace: f32,
    audio_level: f32,
    pub(crate) canvas: Canvas,
    view: Vec<u8>,
}

impl Default for Ada {
    fn default() -> Self {
        Self::new()
    }
}

impl Ada {
    pub fn new() -> Self {
        let (back, part, locks) = make_hair();
        let mut rng = Rng::new(0x9E37_79B9_7F4A_7C15);
        let grain = (0..COLS * ROWS).map(|_| rng.next_f32() - 0.5).collect();
        Self {
            pose: Pose::default(),
            mood: Mood::Smize,
            held: None,
            auto: true,
            idle: None,
            rings: false,
            last_idle: None,
            idle_t: 0.0,
            idle_rings: false,
            aim: Aim::default(),
            next_blink: 1.5,
            blink_t: 9.0,
            last_word: -1,
            t: 0.0,
            proj: Proj::default(),
            back,
            part,
            locks,
            grain,
            rng,
            smoke: Vec::new(),
            emit: 0.0,
            next_idle: 4.0,
            talk: None,
            pace: 1.0,
            audio_level: 0.0,
            canvas: Canvas::new(SCENE_W, SCENE_H),
            view: vec![0; VIEW_W * VIEW_H * 4],
        }
    }

    pub fn time(&self) -> f32 {
        self.t
    }

    pub fn view(&self) -> &[u8] {
        &self.view
    }

    pub fn scene(&self) -> &Canvas {
        &self.canvas
    }

    /// Per-cell film grain in -0.5..0.5, row-major (112×62). The GPU grid pass
    /// reads this as an `R32Float` texture.
    pub fn grain(&self) -> &[f32] {
        &self.grain
    }

    pub fn is_talking(&self) -> bool {
        self.talk.as_ref().is_some_and(|t| t.live)
    }

    pub fn is_mouthing(&self) -> bool {
        self.talk.as_ref().is_some_and(|t| t.live && t.silent)
    }

    pub fn is_speaking_aloud(&self) -> bool {
        self.talk.as_ref().is_some_and(|t| t.live && !t.silent)
    }

    pub fn talk_word(&self) -> i32 {
        self.talk.as_ref().map_or(-1, |t| t.word)
    }

    pub fn current_text(&self) -> Option<&str> {
        self.talk.as_ref().map(|t| t.text.as_str())
    }

    // ---- controls ----

    /// Normalized pointer position in -1..1 (relative to the stage rect and
    /// window), as computed by the demo's pointermove handler.
    pub fn set_cursor(&mut self, nx: f32, ny: f32) {
        self.aim.mx = clamp(nx, -1.0, 1.0);
        self.aim.my = clamp(ny, -1.0, 1.0);
        self.aim.mouse = self.t + 1.6;
    }

    pub fn set_mood(&mut self, mood: Mood) {
        self.mood = mood;
    }

    /// Hold a mouth shape, or clear it. Holding stops the current line, like
    /// the demo's `stop(); held = n`.
    pub fn set_held(&mut self, shape: Option<Shape>) {
        self.stop_talk();
        self.held = shape;
    }

    pub fn set_auto(&mut self, auto: bool) {
        self.auto = auto;
        self.next_idle = self.t + 1.0;
    }

    /// Clear the per-cell film grain (used to compare the grid math against
    /// reference renders without random noise).
    #[doc(hidden)]
    pub fn zero_grain(&mut self) {
        self.grain.fill(0.0);
    }

    /// Start an idle (or toggle it off when it is already running).
    pub fn toggle_idle(&mut self, kind: IdleKind) {
        if self.idle == Some(kind) {
            self.end_idle();
        } else {
            self.act(kind);
        }
    }

    pub fn act(&mut self, kind: IdleKind) {
        self.stop_talk();
        self.held = None;
        if kind == IdleKind::Vape {
            self.rings = !self.rings;
        }
        self.idle = Some(kind);
        self.idle_t = 0.0;
        self.idle_rings = self.rings;
        self.last_idle = Some(kind);
    }

    pub fn end_idle(&mut self) {
        self.idle = None;
        self.next_idle = self.t + 3.5 + self.rng.next_f32() * 5.0;
    }

    // ---- speech ----

    pub fn set_audio_level(&mut self, level: f32) {
        self.audio_level = level.clamp(0.0, 1.0);
    }

    /// Start mouthing/speaking a line. `silent` lines (used by `--demo` and
    /// tests) run on their own clock and end by themselves.
    pub fn start_speech(&mut self, response_id: u64, text: &str, silent: bool) {
        self.held = None;
        // A silent line with nothing to say would never reach its end check.
        if silent && speech::plan(text).words.is_empty() {
            self.talk = None;
            return;
        }
        self.talk = Some(Talk::new(response_id, text, silent, self.t));
    }

    /// Replace the text of the active line as deltas arrive. The plan is
    /// rebuilt; because words only append, the prefix timing stays stable.
    pub fn update_speech_text(&mut self, response_id: u64, text: &str) {
        if let Some(talk) = &mut self.talk
            && talk.response_id == response_id
        {
            talk.set_text(text);
        }
    }

    /// Playback of `response_id` actually started.
    pub fn playback_started(&mut self, response_id: u64, text: &str) {
        self.held = None;
        self.talk = Some(Talk::new(response_id, text, false, self.t));
    }

    /// Playback finished: learn this voice's pace and rest the mouth.
    pub fn playback_finished(&mut self, response_id: u64) {
        let Some(talk) = &self.talk else {
            return;
        };
        if talk.response_id != response_id {
            return;
        }
        if !talk.silent && talk.plan.total > 0.15 {
            let actual = (self.t - talk.started_at).max(0.0);
            let ratio = (actual / talk.plan.total).clamp(0.6, 1.7);
            self.pace = clamp(mix(self.pace, ratio, 0.35), 0.6, 1.7);
        }
        self.talk = None;
    }

    pub fn stop_talk(&mut self) {
        self.talk = None;
    }

    pub fn interrupt_speech(&mut self) {
        self.talk = None;
    }

    /// Caption window: up to five words before and five after the current
    /// word, with the current word isolated for highlighting.
    pub fn caption(&self) -> Option<Caption> {
        let talk = self.talk.as_ref()?;
        if talk.word < 0 {
            return None;
        }
        let words = &talk.plan.words;
        let word = &words[talk.word as usize];
        let a = (talk.word as usize).saturating_sub(5);
        let b = (a + 10).min(words.len() - 1);
        let text = &talk.text;
        Some(Caption {
            before: text[words[a].at..word.at].to_owned(),
            current: text[word.at..word.end].to_owned(),
            after: text[word.end..words[b].end].to_owned(),
        })
    }

    // ---- simulation ----

    pub fn step(&mut self, dt: f32) {
        self.t += dt;
        let o = self.idle_now(dt);
        let want = match o.m {
            Some(m) => m,
            None => self.mouth_now(dt),
        };
        for i in 0..7 {
            let tau = if i == 3 || i == 4 {
                0.022
            } else if want[i] > self.pose.m[i] {
                0.038
            } else {
                0.05
            };
            self.pose.m[i] += (want[i] - self.pose.m[i]) * (1.0 - (-dt / tau).exp());
        }
        let mood = self.mood.params();
        for i in 0..6 {
            let mut v = mood[i];
            if i == 0 {
                v += o.smile;
            }
            if i == 5 {
                v += o.pout;
            }
            self.pose.e[i] += (v - self.pose.e[i]) * (1.0 - (-dt / 0.18).exp());
        }
        let talking = self.is_talking();
        if talking {
            let word = self.talk.as_ref().unwrap().word;
            if word != self.last_word {
                self.last_word = word;
                if word >= 0 {
                    let w = &self.talk.as_ref().unwrap().plan.words[word as usize];
                    if w.big || self.rng.next_f32() < 0.22 {
                        self.pose.beat = 1.0;
                        self.pose.side = self.rng.next_f32() - 0.5;
                    }
                }
            }
        } else {
            self.last_word = -1;
        }
        self.pose.beat *= (-dt / 0.22).exp();
        let brow_target = if talking {
            self.pose.beat * 0.8
        } else {
            o.brow
        };
        self.pose.brow += (brow_target - self.pose.brow) * (1.0 - (-dt / 0.09).exp());
        let nod_target = if talking { self.pose.beat * 0.9 } else { 0.0 };
        self.pose.nod += (nod_target - self.pose.nod) * (1.0 - (-dt / 0.1).exp());

        if self.t > self.aim.next {
            self.aim.next = self.t + 0.7 + self.rng.next_f32() * 2.6;
            let away = self.rng.next_f32() < 0.35;
            self.aim.gx = if away {
                (self.rng.next_f32() - 0.5) * 1.3
            } else {
                (self.rng.next_f32() - 0.5) * 0.2
            };
            self.aim.gy = if away {
                (self.rng.next_f32() - 0.5) * 0.7
            } else {
                0.0
            };
            self.aim.hx = (self.rng.next_f32() - 0.5) * if talking { 0.34 } else { 0.2 };
            self.aim.hy = (self.rng.next_f32() - 0.5) * 0.1;
        }
        let near = self.t < self.aim.mouse && self.idle.is_none();
        let gx = o.gx.unwrap_or(if near { self.aim.mx } else { self.aim.gx });
        let gy = o.gy.unwrap_or(if near { self.aim.my } else { self.aim.gy });
        let head: f32 = if o.fast { 0.11 } else { 0.4 };
        self.pose.gx += (gx - self.pose.gx) * (1.0 - (-dt / 0.045).exp());
        self.pose.gy += (gy - self.pose.gy) * (1.0 - (-dt / 0.045).exp());
        let idle = self.idle.is_some();
        let yaw_base = if idle {
            o.yaw.unwrap_or(0.0)
        } else if near {
            self.aim.mx * 0.32
        } else {
            self.aim.hx
        };
        let yaw_target = yaw_base + (self.t * 0.6).sin() * 0.03;
        let yaw_tau = if idle { head.min(0.16) } else { head };
        self.pose.yaw += (yaw_target - self.pose.yaw) * (1.0 - (-dt / yaw_tau).exp());
        self.pose.lag += (self.pose.yaw - self.pose.lag) * (1.0 - (-dt / 0.28).exp());
        let pitch_base = if idle {
            o.pitch.unwrap_or(0.0)
        } else if near {
            -self.aim.my * 0.12
        } else {
            self.aim.hy
        };
        let pitch_target = pitch_base + (self.t * 0.43).sin() * 0.015;
        let pitch_tau = if idle { 0.14 } else { 0.4 };
        self.pose.pitch += (pitch_target - self.pose.pitch) * (1.0 - (-dt / pitch_tau).exp());
        let roll_target = self.pose.e[4]
            + (self.t * 0.5).sin() * 0.014
            + if talking { self.pose.side * 0.09 } else { 0.0 }
            + o.roll;
        let roll_tau = if idle { 0.15 } else { 0.4 };
        self.pose.roll += (roll_target - self.pose.roll) * (1.0 - (-dt / roll_tau).exp());

        if self.t > self.next_blink {
            self.blink_t = 0.0;
            self.next_blink = self.t
                + if self.rng.next_f32() < 0.15 {
                    0.28
                } else {
                    1.8 + self.rng.next_f32() * 3.6
                };
        }
        self.blink_t += dt;
        self.pose.blink = if self.blink_t < 0.07 {
            self.blink_t / 0.07
        } else if self.blink_t < 0.1 {
            1.0
        } else {
            (1.0 - (self.blink_t - 0.1) / 0.12).max(0.0)
        };

        // A little of the grain moves each frame, so she shimmers like film.
        let n = self.grain.len();
        for _ in 0..90 {
            let i = (self.rng.next_f32() * n as f32) as usize;
            self.grain[i.min(n - 1)] = self.rng.next_f32() - 0.5;
        }
    }

    fn idle_now(&mut self, dt: f32) -> IdleOut {
        if self.is_talking() || self.held.is_some() {
            if self.idle.is_some() {
                self.end_idle();
            }
            self.next_idle = self.next_idle.max(self.t + 3.0);
        }
        if self.idle.is_none() && self.auto && self.t > self.next_idle {
            let candidates: Vec<IdleKind> = IdleKind::ALL
                .into_iter()
                .filter(|k| Some(*k) != self.last_idle)
                .collect();
            let n = (self.rng.next_f32() * candidates.len() as f32) as usize;
            self.act(candidates[n.min(candidates.len() - 1)]);
        }
        let mut o = IdleOut::default();
        if let Some(kind) = self.idle {
            self.idle_t += dt;
            o = idle_out(kind, self.idle_t, self.idle_rings);
            if self.idle_t > kind.len() {
                self.end_idle();
            }
        }
        let tau_prop = if self.idle.is_some() { 0.05 } else { 0.16 };
        let k = 1.0 - (-dt / tau_prop).exp();
        self.pose.prop_can += (o.can - self.pose.prop_can) * k;
        self.pose.prop_vape += (o.vape - self.pose.prop_vape) * k;
        self.pose.prop_phone += (o.phone - self.pose.prop_phone) * k;
        self.pose.tilt += (o.tilt.unwrap_or(-0.1) - self.pose.tilt) * (1.0 - (-dt / 0.06).exp());
        self.pose.led += (o.led - self.pose.led) * (1.0 - (-dt / 0.05).exp());
        if self.pose.bubble > 20.0 && o.bubble == 0.0 {
            self.pose.pop = 1.0;
        }
        self.pose.bubble = o.bubble;
        self.pose.pop *= (-dt / 0.09).exp();
        self.pose.lid_mul +=
            (o.lid.unwrap_or(1.0) - self.pose.lid_mul) * (1.0 - (-dt / 0.05).exp());
        let rings = self.idle_rings && self.idle.is_some();
        if o.blow {
            self.emit += dt;
            let (x, y) = self.proj.p(0.0, 72.0, 10.0);
            if rings {
                if self.emit > 0.62 {
                    self.emit = 0.0;
                    self.smoke.push(Smoke {
                        ring: true,
                        x,
                        y,
                        vx: self.pose.yaw * 60.0,
                        vy: 10.0,
                        r: 7.0,
                        g: 44.0,
                        w: 7.0,
                        a: 0.95,
                        t: 0.0,
                        l: 2.2,
                    });
                }
            } else {
                while self.emit > 0.028 {
                    self.emit -= 0.028;
                    let s = self.rng.next_f32() - 0.5;
                    self.smoke.push(Smoke {
                        ring: false,
                        x: x + s * 8.0,
                        y: y + 2.0,
                        vx: self.pose.yaw * 330.0 + s * 90.0 + 30.0,
                        vy: 46.0 + self.rng.next_f32() * 46.0,
                        r: 9.0,
                        g: 42.0 + self.rng.next_f32() * 36.0,
                        w: 0.0,
                        a: 0.36,
                        t: 0.0,
                        l: 2.6 + self.rng.next_f32() * 1.8,
                    });
                }
            }
        } else {
            self.emit = if rings { 0.6 } else { 0.0 };
        }
        self.puff(dt);
        o
    }

    fn puff(&mut self, dt: f32) {
        for p in &mut self.smoke {
            p.t += dt;
            p.x += p.vx * dt;
            p.y += p.vy * dt;
            p.r += p.g * dt;
            p.vx *= (-dt * 0.9).exp();
            p.vy = mix(p.vy, -20.0, 1.0 - (-dt * 0.8).exp());
        }
        self.smoke.retain(|p| p.t < p.l);
    }

    /// Advance the plan clock while a line is live. For real playback the
    /// clock is steered by the output RMS: when audio is voiced but the plan
    /// is in a gap it catches up; when audio is silent mid-word it waits.
    /// `pace` (learned from completed responses) supplies the baseline rate.
    fn advance_talk_clock(&mut self, dt: f32) {
        let level = self.audio_level;
        let pace = self.pace.max(0.01);
        let Some(talk) = &mut self.talk else {
            return;
        };
        if !talk.live {
            return;
        }
        if talk.silent {
            talk.now += dt;
            return;
        }
        let peak = (talk.peak * (-dt / 2.0).exp()).max(level).max(0.02);
        talk.peak = peak;
        let norm = (level / peak).clamp(0.0, 1.0);
        talk.energy += (norm - talk.energy) * (1.0 - (-dt / 0.03).exp());
        let voiced = talk.energy > 0.2;
        let (in_plan, open) = mouth_open_at(&talk.plan, talk.now);
        let speed = if voiced {
            if open || !in_plan { 1.0 } else { 1.9 }
        } else if open {
            0.35
        } else {
            0.55
        };
        talk.now += dt * speed / pace;
    }

    fn mouth_now(&mut self, dt: f32) -> [f32; 7] {
        if let Some(shape) = self.held {
            return shape.params();
        }
        if !self.is_talking() {
            return shape("rest");
        }
        self.advance_talk_clock(dt);
        let pace = self.pace;
        // The demo's speech clock: T = now * rate / pace + .04 (rate is fixed
        // at 1 here; the real TTS voice sets its own rate).
        let (stop, result) = {
            let Some(talk) = &mut self.talk else {
                return shape("rest");
            };
            let big_t = talk.now / pace + 0.04;
            let mut k: i32 = -1;
            for (i, w) in talk.plan.words.iter().enumerate() {
                if w.t <= big_t {
                    k = i as i32;
                }
            }
            if k != talk.word {
                talk.word = k;
            }
            if k < 0 {
                // Live audio with no text yet (or an empty plan): keep the
                // mouth moving from the playback level. Silent lines rest.
                return if talk.silent {
                    shape("rest")
                } else {
                    fallback_mouth(talk.energy)
                };
            }
            // The browser's "mouth it silently" mode ends by itself once the
            // plan has run out; live playback ends on PlaybackFinished.
            if talk.silent && big_t > talk.plan.total + 0.2 {
                (true, shape("rest"))
            } else {
                let w = &talk.plan.words[k as usize];
                let t = big_t - w.t;
                if t > w.d + 0.03 {
                    let out = if big_t > talk.plan.total {
                        fallback_mouth(talk.energy)
                    } else {
                        shape("rest")
                    };
                    (false, out)
                } else {
                    let mut i = 0usize;
                    while i + 1 < w.seq.len() && w.seq[i + 1].0 <= t {
                        i += 1;
                    }
                    let a = shape(w.seq[i].1);
                    let out = if let Some(n) = w.seq.get(i + 1) {
                        // Lean toward the next sound, the way real mouths do,
                        // but let lips fully close first.
                        let f = clamp((t - w.seq[i].0) / (n.0 - w.seq[i].0), 0.0, 1.0);
                        let k = if w.seq[i].1 == "PP" {
                            0.0
                        } else {
                            f * f * 0.45
                        };
                        let b = shape(n.1);
                        let mut out = [0.0f32; 7];
                        for j in 0..7 {
                            out[j] = mix(a[j], b[j], k);
                        }
                        out
                    } else {
                        a
                    };
                    (false, out)
                }
            }
        };
        if stop {
            self.talk = None;
        }
        result
    }

    // ---- rendering ----

    /// Paint the scene and rebuild the character-grid image.
    pub fn render(&mut self) {
        self.draw_scene();
        self.characters(false);
    }

    /// Render and return the frame as text (the demo's "Copy this frame").
    pub fn render_text(&mut self) -> String {
        self.draw_scene();
        self.characters(true).unwrap_or_default()
    }

    /// Paint without rebuilding the character grid (used by `render`).
    pub fn draw(&mut self) {
        self.draw_scene();
    }

    /// Rebuild the 896×992 RGBA character-grid image from the current scene.
    /// When `want_text` is true, also returns the 112×62 character frame.
    pub fn characters(&mut self, want_text: bool) -> Option<String> {
        let d = self.canvas.data();
        let sc_w = SCENE_W as usize;
        const CHARS: [char; 5] = [' ', '░', '▒', '▓', '█'];
        let mask_table = masks();
        let n = CHARS.len() - 1;
        let mut out_text = if want_text { Some(String::new()) } else { None };
        let mut line = String::new();
        for j in 0..ROWS {
            line.clear();
            for i in 0..COLS {
                let mut r = 0.0f64;
                let mut gr = 0.0f64;
                let mut b = 0.0f64;
                for y in 0..SY {
                    let mut k = ((j * SY + y) * sc_w + i * SX) * 4;
                    for _x in 0..SX {
                        r += d[k] as f64;
                        gr += d[k + 1] as f64;
                        b += d[k + 2] as f64;
                        k += 4;
                    }
                }
                let nf = (SX * SY) as f64;
                r /= nf;
                gr /= nf;
                b /= nf;
                let hi = r.max(gr).max(b);
                let l = (hi * 0.6 + (r * 0.3 + gr * 0.59 + b * 0.11) * 0.4) / 255.0;
                let v = if l < 0.075 {
                    0.0
                } else {
                    let g = self.grain[j * COLS + i] as f64 * (0.2 - 0.16 * l);
                    (l + g).max(0.0)
                };
                let lo = if l < 0.085 { 0.0 } else { 1.0 };
                let idx = (v.powf(1.05) * n as f64).round().clamp(lo, n as f64) as usize;
                if want_text {
                    line.push(CHARS[idx]);
                }
                // The ink keeps the hue of the scene and is lifted, so
                // density carries the light.
                let lift = if hi > 0.0 {
                    (hi + (255.0 - hi) * 0.42) / hi
                } else {
                    0.0
                };
                let fr = (r * lift).min(255.0);
                let fg = (gr * lift).min(255.0);
                let fb = (b * lift).min(255.0);
                let br = 20.0 + r * 0.2;
                let bg = 18.0 + gr * 0.2;
                let bb = 28.0 + b * 0.2;
                let a = &mask_table[idx];
                let empty = idx == 0;
                for y in 0..CH {
                    let row = (j * CH + y) * VIEW_W + i * CW;
                    let q = y * CW;
                    for x in 0..CW {
                        let tt = a[q + x] as f64;
                        let (rr, gg, bbb) = if empty {
                            (20.0, 18.0, 28.0)
                        } else {
                            (
                                br + (fr - br) * tt,
                                bg + (fg - bg) * tt,
                                bb + (fb - bb) * tt,
                            )
                        };
                        let o = (row + x) * 4;
                        self.view[o] = rr.min(255.0) as u8;
                        self.view[o + 1] = gg.min(255.0) as u8;
                        self.view[o + 2] = bbb.min(255.0) as u8;
                        self.view[o + 3] = 255;
                    }
                }
            }
            if let Some(text) = &mut out_text {
                text.push_str(line.trim_end());
                if j + 1 < ROWS {
                    text.push('\n');
                }
            }
        }
        out_text
    }
}

/// A generic open mouth driven by the smoothed output level. Only used while
/// audio is playing but the phoneme plan has no words (text not here yet) or
/// has run out.
fn fallback_mouth(energy: f32) -> [f32; 7] {
    let e = clamp(energy, 0.0, 1.0);
    // Scales to rest at e = 0 so silence does not leave the lips parted.
    [e * 0.78, e * 0.08, e * 0.15, 0.0, 0.0, e * 0.55, e * 0.2]
}

/// Is the plan currently inside a spoken word, and is the planned mouth open?
fn mouth_open_at(plan: &Plan, now: f32) -> (bool, bool) {
    let big_t = now + 0.04;
    if big_t > plan.total {
        return (false, false);
    }
    let mut current: Option<&speech::Word> = None;
    for w in &plan.words {
        if w.t <= big_t {
            current = Some(w);
        }
    }
    let Some(w) = current else {
        return (true, false);
    };
    let t = big_t - w.t;
    if t > w.d + 0.03 {
        return (true, false);
    }
    let mut i = 0usize;
    while i + 1 < w.seq.len() && w.seq[i + 1].0 <= t {
        i += 1;
    }
    let a = shape(w.seq[i].1);
    (true, a[0] > 0.08)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(ada: &mut Ada, seconds: f32) {
        let dt = 1.0 / 34.0;
        let steps = (seconds / dt).round() as usize;
        for _ in 0..steps {
            ada.step(dt);
        }
    }

    #[test]
    fn rest_frame_is_opaque_and_detailed() {
        let mut ada = Ada::new();
        ada.auto = false;
        ada.render();
        let view = ada.view();
        assert_eq!(view.len(), VIEW_W * VIEW_H * 4);
        let pixels = view.as_chunks::<4>().0;
        assert!(pixels.iter().all(|p| p[3] == 255));
        let mut colors = std::collections::HashSet::new();
        for p in pixels {
            colors.insert([p[0], p[1], p[2]]);
        }
        assert!(colors.len() > 200, "only {} colors", colors.len());
        let text = ada.render_text();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), ROWS);
        assert!(lines.iter().all(|l| l.chars().count() <= COLS));
        assert!(text.chars().any(|c| "░▒▓█".contains(c)));
    }

    #[test]
    fn mood_eases_toward_selection() {
        let mut ada = Ada::new();
        ada.auto = false;
        ada.set_mood(Mood::Warm);
        run(&mut ada, 2.0);
        assert!(
            (ada.pose.e[0] - 1.0).abs() < 0.02,
            "smile {}",
            ada.pose.e[0]
        );
        ada.set_mood(Mood::Sad);
        run(&mut ada, 2.0);
        assert!((ada.pose.e[0] + 1.0).abs() < 0.02);
        assert!((ada.pose.e[2] - 1.3).abs() < 0.03);
    }

    #[test]
    fn idle_keyframes_match_demo() {
        let sip = idle_out(IdleKind::Sip, 2.2, false);
        assert!((sip.can - 1.0).abs() < 0.01);
        assert!((sip.tilt.unwrap() + 0.62).abs() < 0.02);
        assert_eq!(sip.m, Some(LIPS));
        assert!((sip.yaw.unwrap() + 0.08).abs() < 0.01);

        let vape = idle_out(IdleKind::Vape, 4.0, true);
        assert!(vape.blow);
        assert!((vape.vape - 0.42).abs() < 0.01);
        assert_eq!(vape.m.unwrap()[2], 1.0); // rounded mouth for rings
        assert_eq!(vape.yaw, Some(0.0));
        let vape_puffs = idle_out(IdleKind::Vape, 4.0, false);
        assert!((vape_puffs.yaw.unwrap() - 0.14).abs() < 0.01);

        let phone = idle_out(IdleKind::Phone, 4.5, false);
        assert!((phone.phone - 1.0).abs() < 0.01);
        assert!((phone.smile - 0.8).abs() < 0.02);
        assert!((phone.gy.unwrap() - 1.35).abs() < 0.01);

        let roll = idle_out(IdleKind::EyeRoll, 1.0, false);
        assert!((roll.gy.unwrap() + 2.0).abs() < 0.01);
        assert!((roll.lid.unwrap() - 1.157).abs() < 0.01);

        let flip = idle_out(IdleKind::HairFlip, 0.45, false);
        assert!(flip.fast);
        assert!((flip.yaw.unwrap() - 0.46).abs() < 0.01);

        let gum = idle_out(IdleKind::Gum, 4.4, false);
        assert!((gum.bubble - 47.0).abs() < 0.01);
        let gum_pop = idle_out(IdleKind::Gum, 4.6, false);
        assert_eq!(gum_pop.bubble, 0.0);
        assert_eq!(gum_pop.m, Some(shape("EH")));
    }

    #[test]
    fn block_masks_have_demo_coverage() {
        let count = |level| block_mask(level).iter().filter(|&&v| v > 0.5).count();
        assert_eq!(count(0), 0);
        assert_eq!(count(1), 32);
        assert_eq!(count(2), 64);
        assert_eq!(count(3), 112);
        assert_eq!(count(4), 128);
    }

    #[test]
    fn mouse_look_moves_eyes_and_head() {
        let mut ada = Ada::new();
        ada.auto = false;
        ada.set_cursor(1.0, 0.0);
        run(&mut ada, 0.4);
        assert!(ada.pose.gx > 0.7, "gx {}", ada.pose.gx);
        assert!(ada.pose.yaw > 0.1, "yaw {}", ada.pose.yaw);
        // Looking left mirrors the movement.
        ada.set_cursor(-1.0, 0.0);
        run(&mut ada, 0.6);
        assert!(ada.pose.gx < -0.7, "gx {}", ada.pose.gx);
        assert!(ada.pose.yaw < -0.1, "yaw {}", ada.pose.yaw);
    }

    #[test]
    fn auto_idles_trigger_only_when_enabled() {
        let mut ada = Ada::new();
        ada.set_auto(false);
        run(&mut ada, 6.0);
        assert!(ada.idle.is_none());
        ada.set_auto(true);
        run(&mut ada, 2.0);
        assert!(ada.idle.is_some());
        let current = ada.idle.unwrap();
        ada.toggle_idle(current);
        assert!(ada.idle.is_none());
    }

    #[test]
    fn held_shapes_and_silent_speech() {
        let mut ada = Ada::new();
        ada.auto = false;
        ada.set_held(Some(Shape::AA));
        assert_eq!(ada.mouth_now(0.01), Shape::AA.params());
        ada.set_held(None);
        assert_eq!(ada.mouth_now(0.01), shape("rest"));

        ada.start_speech(0, "hello world", true);
        run(&mut ada, 0.3);
        assert!(ada.is_talking());
        assert!(ada.talk_word() >= 0);
        let cap = ada.caption().expect("caption while speaking");
        assert!(!cap.current.is_empty());
        assert!(ada.current_text().is_some());
        // A short silent line stops by itself once the plan runs out.
        run(&mut ada, 2.0);
        assert!(!ada.is_talking());
        assert!(ada.caption().is_none());
    }

    #[test]
    fn live_speech_follows_level_and_learns_pace() {
        let mut ada = Ada::new();
        ada.auto = false;
        ada.playback_started(7, "hello world, this is a test of the mouth clock");
        ada.set_audio_level(0.2);
        run(&mut ada, 0.25);
        assert!(ada.talk_word() >= 0, "plan clock did not advance");
        assert!(ada.pose.m[0] > 0.05, "mouth did not open: {:?}", ada.pose.m);
        let before = ada.pace;
        run(&mut ada, 4.0);
        ada.playback_finished(7);
        assert!(!ada.is_talking());
        assert!(ada.pace > before, "pace {} -> {}", before, ada.pace);
    }

    #[test]
    fn silent_lines_without_words_do_not_hang() {
        let mut ada = Ada::new();
        ada.auto = false;
        ada.start_speech(0, " ... ", true);
        assert!(!ada.is_talking());
        ada.start_speech(0, "", true);
        assert!(!ada.is_talking());
        ada.start_speech(0, "hello", true);
        assert!(ada.is_talking());
    }

    #[test]
    fn live_audio_without_text_still_moves_the_mouth() {
        let mut ada = Ada::new();
        ada.auto = false;
        ada.playback_started(3, "");
        ada.set_audio_level(0.2);
        run(&mut ada, 0.25);
        assert!(ada.is_talking());
        assert!(
            ada.pose.m[0] > 0.2,
            "fallback mouth stayed closed: {:?}",
            ada.pose.m
        );
        // Once text arrives the phoneme plan takes over seamlessly.
        ada.update_speech_text(3, "hello world");
        run(&mut ada, 0.2);
        assert!(ada.talk_word() >= 0);
        ada.playback_finished(3);
        assert!(!ada.is_talking());
    }

    #[test]
    fn text_updates_extend_the_active_plan() {
        let mut ada = Ada::new();
        ada.auto = false;
        ada.playback_started(1, "one");
        ada.update_speech_text(1, "one two three");
        run(&mut ada, 0.2);
        assert!(ada.is_talking());
        let text = ada.current_text().unwrap();
        assert_eq!(text, "one two three");
        assert!(ada.talk.as_ref().unwrap().plan.words.len() == 3);
        ada.interrupt_speech();
        assert!(!ada.is_talking());
    }
}

#[cfg(test)]
mod smoke_tests {
    use super::*;

    #[test]
    fn vape_rings_emit_smoke_and_rings_expire() {
        let mut ada = Ada::new();
        ada.auto = false;
        ada.act(IdleKind::Vape);
        assert!(ada.idle_rings);
        for _ in 0..135 {
            ada.step(1.0 / 30.0);
        }
        assert!(!ada.smoke.is_empty(), "vape rings emitted no smoke");
        assert!(
            ada.smoke.iter().all(|p| p.ring),
            "ring mode should only emit rings"
        );
        // Rings live 2.2 s; once the idle is over and they age out, smoke clears.
        for _ in 0..300 {
            ada.step(1.0 / 30.0);
        }
        assert!(ada.smoke.is_empty(), "smoke did not expire");
    }
}
