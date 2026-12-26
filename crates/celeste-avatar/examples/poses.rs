//! Headless frame renderer for visual iteration and reference comparison.
//!
//! Usage:
//!   cargo run -p celeste-avatar --example poses -- [output_dir] [reference_dir]
//!
//! Writes `<output_dir>/ours_<scenario>.scene.png` (336×372 raw canvas) and
//! `ours_<scenario>.png` (896×992 character grid). When a matching
//! `<reference_dir>/<scenario>.scene.png` exists, prints a pixel difference
//! summary against it.

#![allow(clippy::chunks_exact_to_as_chunks, clippy::type_complexity)]

use celeste_avatar::portrait::{Ada, IdleKind, Mood, Shape};
use std::path::{Path, PathBuf};

fn write_png(path: &Path, rgba: &[u8], width: u32, height: u32) {
    let file = std::fs::File::create(path).expect("create png");
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().expect("png header");
    writer.write_image_data(rgba).expect("png data");
}

fn read_png(path: &Path) -> Option<(Vec<u8>, u32, u32)> {
    let file = std::fs::File::open(path).ok()?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let bytes = &buf[..info.buffer_size()];
    // Expand grayscale/RGB to RGBA if needed.
    let out = match info.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => bytes
            .chunks_exact(3)
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        _ => return None,
    };
    Some((out, info.width, info.height))
}

fn diff(ours: &[u8], reference: &[u8]) -> (f64, u8, f64, f64) {
    assert_eq!(ours.len(), reference.len());
    let mut sum = 0u64;
    let mut max = 0u8;
    let mut over2 = 0usize;
    let mut over8 = 0usize;
    let pixels = ours.len() / 4;
    for (a, b) in ours.chunks_exact(4).zip(reference.chunks_exact(4)) {
        let mut pdiff = 0u8;
        for c in 0..3 {
            let d = a[c].abs_diff(b[c]);
            sum += d as u64;
            max = max.max(d);
            pdiff = pdiff.max(d);
        }
        if pdiff > 2 {
            over2 += 1;
        }
        if pdiff > 8 {
            over8 += 1;
        }
    }
    (
        sum as f64 / (pixels * 3) as f64,
        max,
        over2 as f64 * 100.0 / pixels as f64,
        over8 as f64 * 100.0 / pixels as f64,
    )
}

fn main() {
    let mut args = std::env::args().skip(1);
    let out = PathBuf::from(args.next().unwrap_or_else(|| "target/ada_ref".into()));
    let reference = args.next().map(PathBuf::from);
    std::fs::create_dir_all(&out).expect("create output dir");

    let scenarios: Vec<(&str, Box<dyn Fn(&mut Ada)>)> = vec![
        ("rest", Box::new(|_| {})),
        ("mood_warm", Box::new(|a| a.set_mood(Mood::Warm))),
        ("mood_shook", Box::new(|a| a.set_mood(Mood::Shook))),
        ("mood_sad", Box::new(|a| a.set_mood(Mood::Sad))),
        ("mood_pout", Box::new(|a| a.set_mood(Mood::Pout))),
        ("mood_unb", Box::new(|a| a.set_mood(Mood::Unbothered))),
        ("mouth_AA", Box::new(|a| a.pose.m = Shape::AA.params())),
        ("mouth_OO", Box::new(|a| a.pose.m = Shape::OO.params())),
        ("mouth_EE", Box::new(|a| a.pose.m = Shape::EE.params())),
        ("mouth_PP", Box::new(|a| a.pose.m = Shape::PP.params())),
        ("mouth_FF", Box::new(|a| a.pose.m = Shape::FF.params())),
        ("mouth_TH", Box::new(|a| a.pose.m = Shape::TH.params())),
        ("mouth_EH", Box::new(|a| a.pose.m = Shape::EH.params())),
        ("mouth_OH", Box::new(|a| a.pose.m = Shape::OH.params())),
        (
            "look_right",
            Box::new(|a| {
                a.pose.gx = 1.0;
                a.pose.gy = 0.0;
                a.pose.yaw = 0.3;
                a.pose.pitch = 0.05;
                a.pose.roll = 0.05;
            }),
        ),
        (
            "look_down",
            Box::new(|a| {
                a.pose.gx = 0.0;
                a.pose.gy = 1.0;
                a.pose.yaw = 0.0;
                a.pose.pitch = -0.12;
            }),
        ),
    ];

    for (name, setup) in &scenarios {
        let mut ada = Ada::new();
        setup(&mut ada);
        if name.starts_with("mood_") {
            ada.pose.e = ada.mood.params();
        }
        ada.render();
        let scene = ada.scene();
        write_png(
            &out.join(format!("ours_{name}.scene.png")),
            scene.data(),
            scene.width(),
            scene.height(),
        );
        write_png(
            &out.join(format!("ours_{name}.png")),
            ada.view(),
            celeste_avatar::portrait::VIEW_W as u32,
            celeste_avatar::portrait::VIEW_H as u32,
        );
        if let Some(dir) = &reference
            && let Some((reference_pixels, rw, rh)) =
                read_png(&dir.join(format!("{name}.scene.png")))
            && rw == scene.width()
            && rh == scene.height()
        {
            let (mean, max, over2, over8) = diff(scene.data(), &reference_pixels);
            println!("{name:12} mean {mean:.3}  max {max:3}  >2 {over2:.2}%  >8 {over8:.2}%");
            let heat: Vec<u8> = scene
                .data()
                .chunks_exact(4)
                .zip(reference_pixels.chunks_exact(4))
                .flat_map(|(a, b)| {
                    let d = (0..3).map(|c| a[c].abs_diff(b[c])).max().unwrap_or(0);
                    let v = d.saturating_mul(4);
                    [v, v, v, 255]
                })
                .collect();
            write_png(
                &out.join(format!("{name}.diff.png")),
                &heat,
                scene.width(),
                scene.height(),
            );
        }
    }

    // Grain-free rest frames for exact grid-math comparison.
    let mut zg = Ada::new();
    zg.zero_grain();
    std::fs::write(out.join("ours_rest_zg.txt"), zg.render_text()).expect("write zg frame");

    // Text frame for the rest pose.
    let mut ada = Ada::new();
    let blocks_text = ada.render_text();
    std::fs::write(out.join("ours_rest.txt"), &blocks_text).expect("write block frame");

    // A few idle snapshots for eyeballing (simulation randomness differs from
    // the browser, so these are not pixel-compared).
    for (name, kind, secs) in [
        ("sip", IdleKind::Sip, 2.6f32),
        ("vape", IdleKind::Vape, 2.0),
        ("vape_ring", IdleKind::Vape, 4.5),
        ("phone", IdleKind::Phone, 4.5),
        ("eyeroll", IdleKind::EyeRoll, 1.0),
        ("hairflip", IdleKind::HairFlip, 0.7),
        ("gum", IdleKind::Gum, 3.8),
        ("gum_pop", IdleKind::Gum, 4.65),
    ] {
        let mut ada = Ada::new();
        ada.act(kind);
        let steps = (secs * 30.0).round() as usize;
        for _ in 0..steps {
            ada.step(1.0 / 30.0);
        }
        ada.render();
        write_png(
            &out.join(format!("ours_{name}.png")),
            ada.view(),
            celeste_avatar::portrait::VIEW_W as u32,
            celeste_avatar::portrait::VIEW_H as u32,
        );
    }
}
