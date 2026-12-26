//! A small Canvas2D-shaped drawing layer on top of `tiny-skia`.
//!
//! The Ada demo draws its scene with the browser's 2D canvas API. Keeping a
//! thin stateful wrapper here lets the portrait code read almost line-for-line
//! like the original while staying a plain CPU rasterizer with no Bevy or
//! window dependency.

use tiny_skia::{
    Color, FillRule, GradientStop, LineCap, LineJoin, LinearGradient, Mask, Paint, Path,
    PathBuilder, Pixmap, Point, RadialGradient, Rect, Shader, SpreadMode, Stroke, Transform,
};

pub use tiny_skia::PathBuilder as Builder;

/// CSS-style `#rrggbb`.
pub fn rgb(hex: u32) -> Color {
    Color::from_rgba8(
        ((hex >> 16) & 0xff) as u8,
        ((hex >> 8) & 0xff) as u8,
        (hex & 0xff) as u8,
        255,
    )
}

/// CSS-style `rgba(r, g, b, a)` with 0..255 channels and a 0..1 alpha.
pub fn rgba(r: u8, g: u8, b: u8, a: f32) -> Color {
    Color::from_rgba(
        r as f32 / 255.0,
        g as f32 / 255.0,
        b as f32 / 255.0,
        a.clamp(0.0, 1.0),
    )
    .expect("color channels are in range")
}

/// What a fill should paint with. Gradients are defined in the user space
/// active at fill time, matching how the demo creates and immediately uses
/// each gradient.
#[derive(Clone, Debug)]
pub enum FillStyle {
    Color(Color),
    Linear {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        stops: Vec<(f32, Color)>,
    },
    Radial {
        x0: f32,
        y0: f32,
        r0: f32,
        x1: f32,
        y1: f32,
        r1: f32,
        stops: Vec<(f32, Color)>,
    },
}

impl From<Color> for FillStyle {
    fn from(color: Color) -> Self {
        Self::Color(color)
    }
}

pub fn linear(x0: f32, y0: f32, x1: f32, y1: f32, stops: &[(f32, Color)]) -> FillStyle {
    FillStyle::Linear {
        x0,
        y0,
        x1,
        y1,
        stops: stops.to_vec(),
    }
}

pub fn radial(
    x0: f32,
    y0: f32,
    r0: f32,
    x1: f32,
    y1: f32,
    r1: f32,
    stops: &[(f32, Color)],
) -> FillStyle {
    FillStyle::Radial {
        x0,
        y0,
        r0,
        x1,
        y1,
        r1,
        stops: stops.to_vec(),
    }
}

fn stops(stops: &[(f32, Color)]) -> Vec<GradientStop> {
    stops
        .iter()
        .map(|&(position, color)| GradientStop::new(position, color))
        .collect()
}

fn shader(style: &FillStyle) -> Shader<'static> {
    match style {
        FillStyle::Color(color) => Shader::SolidColor(*color),
        FillStyle::Linear {
            x0,
            y0,
            x1,
            y1,
            stops: s,
        } => LinearGradient::new(
            Point::from_xy(*x0, *y0),
            Point::from_xy(*x1, *y1),
            stops(s),
            SpreadMode::Pad,
            Transform::identity(),
        )
        .unwrap_or_else(|| Shader::SolidColor(s.last().map_or(Color::BLACK, |&(_, c)| c))),
        FillStyle::Radial {
            x0,
            y0,
            r0,
            x1,
            y1,
            r1,
            stops: s,
        } => {
            let same_center = (*x0 - *x1).abs() < 1e-4 && (*y0 - *y1).abs() < 1e-4;
            let shader = if same_center && *r0 > 0.0 && *r1 > 0.0 {
                // tiny-skia 0.11 only models a focal point (inner radius 0).
                // For concentric two-radius gradients, remap the stop
                // positions from [r0, r1] into [0, r1]; padding supplies the
                // flat inner disc.
                let remapped = s
                    .iter()
                    .map(|&(pos, color)| {
                        GradientStop::new(((*r0 + pos * (*r1 - *r0)) / *r1).clamp(0.0, 1.0), color)
                    })
                    .collect();
                RadialGradient::new(
                    Point::from_xy(*x1, *y1),
                    Point::from_xy(*x1, *y1),
                    *r1,
                    remapped,
                    SpreadMode::Pad,
                    Transform::identity(),
                )
            } else {
                // Different centers: approximate the offset inner circle with
                // a focal point at its center (the demo's inner radius is 1px).
                RadialGradient::new(
                    Point::from_xy(*x0, *y0),
                    Point::from_xy(*x1, *y1),
                    *r1,
                    stops(s),
                    SpreadMode::Pad,
                    Transform::identity(),
                )
            };
            shader.unwrap_or_else(|| Shader::SolidColor(s.last().map_or(Color::BLACK, |&(_, c)| c)))
        }
    }
}

#[derive(Clone)]
struct State {
    transform: Transform,
    clip: Option<Mask>,
    line_width: f32,
    line_cap: LineCap,
    line_join: LineJoin,
}

/// A tiny RGBA canvas with the Canvas2D state we actually use.
pub struct Canvas {
    pixmap: Pixmap,
    state: State,
    stack: Vec<State>,
}

impl Canvas {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            pixmap: Pixmap::new(width, height).expect("non-empty canvas"),
            state: State {
                transform: Transform::identity(),
                clip: None,
                line_width: 1.0,
                line_cap: LineCap::Butt,
                line_join: LineJoin::Miter,
            },
            stack: Vec::new(),
        }
    }

    pub fn width(&self) -> u32 {
        self.pixmap.width()
    }

    pub fn height(&self) -> u32 {
        self.pixmap.height()
    }

    /// Premultiplied RGBA8 pixels.
    pub fn data(&self) -> &[u8] {
        self.pixmap.data()
    }

    pub fn set_transform(&mut self, transform: Transform) {
        self.state.transform = transform;
    }

    pub fn translate(&mut self, x: f32, y: f32) {
        // Canvas2D mutates the CTM on the right: CTM' = CTM * T.
        self.state.transform = self
            .state
            .transform
            .pre_concat(Transform::from_translate(x, y));
    }

    pub fn scale(&mut self, sx: f32, sy: f32) {
        self.state.transform = self
            .state
            .transform
            .pre_concat(Transform::from_scale(sx, sy));
    }

    /// Angle in radians, clockwise on screen (Canvas2D convention).
    pub fn rotate(&mut self, radians: f32) {
        self.state.transform = self
            .state
            .transform
            .pre_concat(Transform::from_rotate(radians.to_degrees()));
    }

    pub fn save(&mut self) {
        self.stack.push(self.state.clone());
    }

    pub fn restore(&mut self) {
        if let Some(state) = self.stack.pop() {
            self.state = state;
        }
    }

    pub fn set_line_width(&mut self, width: f32) {
        self.state.line_width = width;
    }

    pub fn set_line_cap_round(&mut self) {
        self.state.line_cap = LineCap::Round;
    }

    pub fn set_line_join_round(&mut self) {
        self.state.line_join = LineJoin::Round;
    }

    /// Intersect the clip region with `path` (Canvas2D `clip()`).
    pub fn clip(&mut self, path: &Path) {
        match &mut self.state.clip {
            Some(mask) => {
                mask.intersect_path(path, FillRule::Winding, true, self.state.transform);
            }
            None => {
                let mut mask = Mask::new(self.pixmap.width(), self.pixmap.height())
                    .expect("non-empty canvas mask");
                mask.fill_path(path, FillRule::Winding, true, self.state.transform);
                self.state.clip = Some(mask);
            }
        }
    }

    pub fn fill(&mut self, path: &Path, style: impl Into<FillStyle>) {
        let style = style.into();
        let paint = Paint {
            anti_alias: true,
            force_hq_pipeline: true,
            shader: shader(&style),
            ..Default::default()
        };
        self.pixmap.fill_path(
            path,
            &paint,
            FillRule::Winding,
            self.state.transform,
            self.state.clip.as_ref(),
        );
    }

    pub fn fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32, style: impl Into<FillStyle>) {
        self.fill(&rect(x, y, w, h), style);
    }

    pub fn stroke(&mut self, path: &Path, color: Color, width: f32) {
        let paint = Paint {
            anti_alias: true,
            force_hq_pipeline: true,
            shader: Shader::SolidColor(color),
            ..Default::default()
        };
        let stroke = Stroke {
            width: width.max(0.0),
            line_cap: self.state.line_cap,
            line_join: self.state.line_join,
            miter_limit: 10.0,
            dash: None,
        };
        self.pixmap.stroke_path(
            path,
            &paint,
            &stroke,
            self.state.transform,
            self.state.clip.as_ref(),
        );
    }

    /// Stroke with the current line width (Canvas2D `line()` without `lineWidth=`).
    pub fn stroke_current(&mut self, path: &Path, color: Color) {
        let width = self.state.line_width;
        self.stroke(path, color, width);
    }

    /// Clear the whole canvas to an opaque color, ignoring transform and clip.
    pub fn clear(&mut self, color: Color) {
        let c = color.premultiply().to_color_u8();
        let (r, g, b, a) = (c.red(), c.green(), c.blue(), c.alpha());
        for pixel in self.pixmap.data_mut().as_chunks_mut::<4>().0 {
            *pixel = [r, g, b, a];
        }
    }
}

/// Finish a builder into a path. Callers only build non-empty paths.
pub fn finish(builder: Builder) -> Path {
    builder.finish().expect("path is non-empty")
}

pub fn rect(x: f32, y: f32, w: f32, h: f32) -> Path {
    PathBuilder::from_rect(Rect::from_xywh(x, y, w, h).expect("positive rect"))
}

/// Ellipse centered at `(cx, cy)`, optionally rotated (radians).
pub fn ellipse(cx: f32, cy: f32, rx: f32, ry: f32, rotation: f32) -> Path {
    let oval =
        PathBuilder::from_oval(Rect::from_ltrb(-rx, -ry, rx, ry).expect("positive ellipse radii"))
            .expect("positive ellipse radii");
    if rotation == 0.0 {
        return oval
            .transform(Transform::from_translate(cx, cy))
            .expect("finite transform");
    }
    oval.transform(Transform::from_rotate(rotation.to_degrees()).post_translate(cx, cy))
        .expect("finite transform")
}

/// Canvas2D `arc(x, y, r, start, end)`. Full sweeps of at least 2π become a
/// true circle; partial arcs are finely tessellated (only used for two tiny
/// ring strokes in the portrait).
pub fn arc(cx: f32, cy: f32, r: f32, start: f32, end: f32) -> Path {
    if end - start >= std::f32::consts::TAU {
        return PathBuilder::from_circle(cx, cy, r).expect("positive radius");
    }
    let steps = 64;
    let mut b = PathBuilder::new();
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let a = start + (end - start) * t;
        let x = cx + a.cos() * r;
        let y = cy + a.sin() * r;
        if i == 0 {
            b.move_to(x, y);
        } else {
            b.line_to(x, y);
        }
    }
    finish(b)
}

/// Canvas2D `roundRect(x, y, w, h, r)` via circular corner cubics.
pub fn round_rect(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Path {
    let r = radius.min(w * 0.5).min(h * 0.5).max(0.0);
    let k = 0.552_284_8 * r;
    let mut b = PathBuilder::new();
    b.move_to(x + r, y);
    b.line_to(x + w - r, y);
    b.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    b.line_to(x + w, y + h - r);
    b.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    b.line_to(x + r, y + h);
    b.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    b.line_to(x, y + r);
    b.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    b.close();
    finish(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canvas_fills_and_clips() {
        let mut canvas = Canvas::new(8, 8);
        canvas.clear(rgb(0));
        canvas.fill_rect(0.0, 0.0, 4.0, 4.0, rgb(0xff0000));
        assert_eq!(&canvas.data()[0..4], &[255, 0, 0, 255]);
        assert_eq!(&canvas.data()[(7 * 8 + 7) * 4..][..4], &[0, 0, 0, 255]);

        canvas.save();
        canvas.clip(&rect(0.0, 0.0, 2.0, 2.0));
        canvas.fill_rect(0.0, 0.0, 8.0, 8.0, rgb(0x00ff00));
        canvas.restore();
        assert_eq!(&canvas.data()[0..4], &[0, 255, 0, 255]);
        assert_eq!(&canvas.data()[(3 * 8 + 3) * 4..][..4], &[255, 0, 0, 255]);
    }
}
