//! Bevy material for the character-grid pass.
//!
//! The portrait scene is a 336×372 `Rgba8Unorm` image (raw sRGB bytes, matching
//! the CPU canvas). The material's fragment shader samples it into 112×62
//! cells and paints the shade-block pixels, so the CPU never builds the
//! 896×992 frame during normal playback.

use bevy::{
    asset::{AssetPath, embedded_asset, embedded_path},
    prelude::*,
    render::render_resource::{AsBindGroup, ShaderType},
    shader::ShaderRef,
    sprite_render::{AlphaMode2d, Material2d, Material2dPlugin},
};

pub struct GridPlugin;

impl Plugin for GridPlugin {
    fn build(&self, app: &mut App) {
        embedded_asset!(app, "shaders/grid.wgsl");
        app.add_plugins(Material2dPlugin::<GridMaterial>::default());
    }
}

#[derive(Clone, Copy, Debug, ShaderType)]
pub struct GridParams {
    /// `x`: 0 = shade blocks (░▒▓█), 1 = raw 336×372 vector scene, 2+ reserved.
    pub mode: Vec4,
}

impl Default for GridParams {
    fn default() -> Self {
        Self {
            mode: Vec4::new(0.0, 0.0, 0.0, 0.0),
        }
    }
}

#[derive(Asset, TypePath, AsBindGroup, Clone, Debug)]
pub struct GridMaterial {
    #[uniform(0)]
    pub params: GridParams,
    /// 336×372 `Rgba8Unorm` scene painted by `tiny-skia`.
    #[texture(1)]
    pub scene: Handle<Image>,
    /// 112×62 `R32Float` per-cell grain in -0.5..0.5.
    #[texture(2)]
    pub grain: Handle<Image>,
}

impl Material2d for GridMaterial {
    fn fragment_shader() -> ShaderRef {
        ShaderRef::Path(
            AssetPath::from_path_buf(embedded_path!("shaders/grid.wgsl")).with_source("embedded"),
        )
    }

    fn alpha_mode(&self) -> AlphaMode2d {
        AlphaMode2d::Opaque
    }
}
