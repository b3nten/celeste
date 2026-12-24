use celeste_core::{CancelToken, ToolError, ToolOutput};
use celeste_media::image;

pub(super) fn load(
    path: &str,
    bytes: Vec<u8>,
    cancel: &CancelToken,
) -> Result<ToolOutput, ToolError> {
    if cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    let prepared =
        image::prepare_bytes(path, bytes).map_err(|err| ToolError::failed(err.to_string()))?;
    if cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    let mut note = String::new();
    if prepared.downscaled {
        note = format!(
            ", downscaled from {}x{}",
            prepared.source_width, prepared.source_height
        );
    } else if prepared.reencoded {
        note.push_str(", re-encoded");
    }
    if prepared.first_frame_only {
        note.push_str(", first frame only");
    }
    let size = prepared.attachment.data.len();
    let mut output = ToolOutput::text(caption(path, size, prepared.width, prepared.height, &note));
    output.annotation = Some(format!("{}x{}", prepared.width, prepared.height));
    output.attachments.push(prepared.attachment);
    Ok(output)
}

fn format_size(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{}KB", bytes.div_ceil(1024))
    }
}

fn caption(path: &str, bytes: usize, width: u32, height: u32, note: &str) -> String {
    format!(
        "[image: {path} {} {width}x{height}{note}]",
        format_size(bytes)
    )
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Cursor;

    use ::image::{DynamicImage, ImageFormat as Format, ImageReader};

    use crate::Read;
    use celeste_core::Tool;
    use serde_json::json;

    use super::*;
    use crate::args::testing::Fixture;

    fn save(fx: &Fixture<Read>, name: &str, width: u32, height: u32, format: Format) {
        DynamicImage::new_rgb8(width, height)
            .save_with_format(fx.path(name), format)
            .unwrap();
    }

    fn probe_data(bytes: &[u8]) -> (Format, u32, u32) {
        let reader = ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .unwrap();
        let format = reader.format().unwrap();
        let (width, height) = reader.into_dimensions().unwrap();
        (format, width, height)
    }

    #[tokio::test]
    async fn an_image_is_returned_with_a_caption_and_its_bytes() {
        let fx = Fixture::new(Read::new);
        save(&fx, "tiny.png", 4, 2, Format::Png);
        let output = fx.output(json!({"path": "tiny.png"})).await.unwrap();
        assert!(output.text.contains("tiny.png"), "{}", output.text);
        assert!(output.text.contains("4x2"), "{}", output.text);
        assert!(output.text.starts_with("[image: "), "{}", output.text);
        assert_eq!(output.annotation.as_deref(), Some("4x2"));
        let image = &output.attachments[0];
        assert_eq!(image.media_type, "image/png");
        assert_eq!(image.data, fs::read(fx.path("tiny.png")).unwrap());
    }

    #[tokio::test]
    async fn the_file_path_alias_is_accepted() {
        let fx = Fixture::new(Read::new);
        save(&fx, "tiny.png", 1, 1, Format::Png);
        let output = fx.output(json!({"file_path": "tiny.png"})).await.unwrap();
        assert_eq!(output.annotation.as_deref(), Some("1x1"));
    }

    #[tokio::test]
    async fn corrupt_images_are_rejected() {
        let fx = Fixture::new(Read::new);
        fs::write(fx.path("notes.txt"), b"\x89PNG\r\n\x1a\ncorrupt").unwrap();
        let error = fx.run(json!({"path": "notes.txt"})).await.unwrap_err();
        assert!(error.to_string().contains("image"), "{error}");
    }

    #[tokio::test]
    async fn missing_and_directory_paths_are_explained() {
        let fx = Fixture::new(Read::new);
        fx.write("dir/file", "x");
        let missing = fx.run(json!({"path": "missing.png"})).await.unwrap_err();
        assert_eq!(missing.kind(), Some(celeste_core::FailureKind::NotFound));
        let directory = fx.run(json!({"path": "dir"})).await.unwrap_err();
        assert!(directory.to_string().contains("directory"), "{directory}");
    }

    #[tokio::test]
    async fn an_oversized_png_is_downscaled_with_an_honest_caption() {
        let fx = Fixture::new(Read::new);
        save(&fx, "wide.png", 2000, 100, Format::Png);
        let output = fx.output(json!({"path": "wide.png"})).await.unwrap();
        assert!(
            output.text.contains("downscaled from 2000x100"),
            "{}",
            output.text
        );
        let image = &output.attachments[0];
        assert_eq!(image.media_type, "image/png");
        let (format, width, height) = probe_data(&image.data);
        assert_eq!(format, Format::Png);
        assert_eq!(width, 1568, "long edge must land exactly on the API limit");
        assert!(height <= 79, "aspect ratio broken: {width}x{height}");
        assert!(
            output.text.contains(&format!("{width}x{height}")),
            "caption must report shipped dimensions: {}",
            output.text
        );
    }

    #[tokio::test]
    async fn an_oversized_gif_becomes_a_png_first_frame() {
        let fx = Fixture::new(Read::new);
        save(&fx, "banner.gif", 2000, 8, Format::Gif);
        let output = fx.output(json!({"path": "banner.gif"})).await.unwrap();
        let image = &output.attachments[0];
        assert_eq!(image.media_type, "image/png");
        assert!(
            output.text.contains("downscaled from 2000x8"),
            "{}",
            output.text
        );
        assert!(output.text.contains("first frame only"), "{}", output.text);
        assert_eq!(probe_data(&image.data).0, Format::Png);
    }

    #[tokio::test]
    async fn a_small_gif_passes_through_unchanged() {
        let fx = Fixture::new(Read::new);
        save(&fx, "tiny.gif", 4, 2, Format::Gif);
        let output = fx.output(json!({"path": "tiny.gif"})).await.unwrap();
        let image = &output.attachments[0];
        assert_eq!(image.media_type, "image/gif");
        assert!(
            !output.text.contains("first frame only"),
            "pass-through keeps animation: {}",
            output.text
        );
        assert_eq!(image.data, fs::read(fx.path("tiny.gif")).unwrap());
    }

    #[tokio::test]
    async fn a_view_that_is_cancelled_stops() {
        let fx = Fixture::new(Read::new);
        save(&fx, "tiny.png", 1, 1, Format::Png);
        fx.ctx.cancel.cancel();
        assert_eq!(
            fx.output(json!({"path": "tiny.png"})).await.unwrap_err(),
            ToolError::Cancelled
        );
    }

    #[test]
    fn the_spec_has_only_a_path_and_no_sandbox_switch() {
        let fx = Fixture::new(Read::new);
        let spec = fx.tool.spec();
        assert_eq!(spec.name, "read");
        assert_eq!(spec.schema["additionalProperties"], false);
        assert!(spec.schema["properties"].get("path").is_some());
        assert!(spec.schema["properties"].get("sandbox").is_none());
    }
}
