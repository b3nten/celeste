//! Turning an image file, raw bytes, or a clipboard buffer into an
//! [`Attachment`] that is safe to send.
//!
//! Every path ends in the same preparation: decode the image, pass the
//! original bytes through when they already fit, otherwise make them fit by
//! downscaling and re-encoding. Decoding is not optional even on the
//! pass-through path: a corrupt file shipped undecoded poisons message history
//! and fails every later request.

use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::Path;

use celeste_core::Attachment;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat as Format, ImageReader, RgbaImage};
use thiserror::Error;

/// Providers reject images over 5MB base64; 3MB raw is ~4MB encoded, which
/// leaves headroom.
const MAX_RAW_BYTES: usize = 3 * 1024 * 1024;
/// Providers downscale anything over 1568px on the long edge anyway, so ship
/// fewer bytes and do it here.
const MAX_EDGE: u32 = 1568;
/// Refuse absurdly large inputs up front. Decoding also has a pixel cap below.
const MAX_INPUT_BYTES: u64 = 50 * 1024 * 1024;
/// Decode-bomb guard: a tiny file can declare huge dimensions and balloon into
/// gigabytes of RGBA.
const MAX_PIXELS: u64 = 50_000_000;

/// Why an image could not be prepared.
#[derive(Debug, Error)]
pub enum Error {
    /// Opening or reading the file failed.
    #[error("{path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{path}: is a directory")]
    Directory { path: String },
    #[error("{path}: only regular files can be loaded")]
    NotRegularFile { path: String },
    #[error("image exceeds 50 MiB")]
    InputTooLarge,
    #[error("{name} is not an image (unrecognized format)")]
    UnrecognizedFormat { name: String },
    #[error("unsupported image format {format}: only png, jpeg, gif, and webp can be viewed")]
    UnsupportedFormat { format: &'static str },
    #[error("cannot read image header from {name}: {message}")]
    Header { name: String, message: String },
    #[error("image too large to decode ({width}x{height}; limit {limit} pixels)")]
    TooManyPixels { width: u32, height: u32, limit: u64 },
    #[error("cannot decode {name}: {message}")]
    Decode { name: String, message: String },
    #[error("cannot encode image: {message}")]
    Encode { message: String },
    #[error("{name} is too large to view ({size} after downscaling; limit {limit})")]
    OutputTooLarge {
        name: String,
        size: String,
        limit: String,
    },
    #[error("image dimensions must be positive")]
    ZeroDimensions,
    #[error("RGBA buffer has {actual} bytes; {width}x{height} needs {expected}")]
    RgbaLength {
        width: u32,
        height: u32,
        expected: u64,
        actual: usize,
    },
}

/// An attachment together with what preparation did to it.
///
/// Callers that only need the payload use [`from_bytes`], [`from_rgba`] or
/// [`open`]. A caller that describes the image to the model (the read tool's
/// caption, for instance) needs to say what changed, so it uses the
/// `prepare_*` functions and reads the details here.
#[derive(Debug, Clone)]
pub struct Prepared {
    /// The prepared payload, ready to attach to a message.
    pub attachment: Attachment,
    /// Width of the prepared image.
    pub width: u32,
    /// Height of the prepared image.
    pub height: u32,
    /// Width of the image before any downscaling.
    pub source_width: u32,
    /// Height of the image before any downscaling.
    pub source_height: u32,
    /// Whether the image was scaled down to fit the 1568px long-edge limit.
    pub downscaled: bool,
    /// Whether the bytes were encoded again. Downscaling implies encoding.
    pub reencoded: bool,
    /// Whether an animated GIF or WebP lost all but its first frame.
    pub first_frame_only: bool,
}

/// Whether `bytes` start with the signature of a supported image format.
///
/// This is a cheap content probe for callers deciding whether to treat a file
/// as an image at all. It does not validate or decode the image.
pub fn is_image(bytes: &[u8]) -> bool {
    matches!(
        image::guess_format(bytes),
        Ok(Format::Png | Format::Jpeg | Format::Gif | Format::WebP)
    )
}

/// Read an image from the filesystem and prepare it.
///
/// Only regular files are loaded, and never more than 50 MiB of them, even if
/// the file grows while it is being read. Symlinks are followed; a link that
/// resolves to a directory or special file is rejected like the target itself.
pub fn open(path: impl AsRef<Path>) -> Result<Attachment, Error> {
    prepare_open(path).map(|prepared| prepared.attachment)
}

/// Like [`open`], but also reports what preparation did.
pub fn prepare_open(path: impl AsRef<Path>) -> Result<Prepared, Error> {
    let path = path.as_ref();
    let name = path.to_string_lossy().into_owned();
    let bytes = read_file(path, &name)?;
    prepare_bytes(name, bytes)
}

/// Prepare an image already in memory.
///
/// `name` is used for error messages and as the attachment name (its final
/// path component, if it looks like a path).
pub fn from_bytes(name: impl Into<String>, bytes: Vec<u8>) -> Result<Attachment, Error> {
    prepare_bytes(name, bytes).map(|prepared| prepared.attachment)
}

/// Like [`from_bytes`], but also reports what preparation did.
pub fn prepare_bytes(name: impl Into<String>, bytes: Vec<u8>) -> Result<Prepared, Error> {
    let name = name.into();
    if bytes.len() as u64 > MAX_INPUT_BYTES {
        return Err(Error::InputTooLarge);
    }
    let (format, width, height) = probe(&name, &bytes)?;
    // Decode fully even on the pass-through path.
    let pixels =
        image::load_from_memory_with_format(&bytes, format).map_err(|err| Error::Decode {
            name: name.clone(),
            message: err.to_string(),
        })?;

    if bytes.len() <= MAX_RAW_BYTES && width.max(height) <= MAX_EDGE {
        let attachment = Attachment::new(
            &name,
            media_type(format).expect("validated image format"),
            bytes,
        );
        return Ok(Prepared {
            attachment,
            width,
            height,
            source_width: width,
            source_height: height,
            downscaled: false,
            reencoded: false,
            first_frame_only: false,
        });
    }

    // Too big for the API: downscale to fit MAX_EDGE and re-encode. JPEG stays
    // JPEG (photos recompress far smaller); everything else becomes PNG since
    // gif/webp encoding is not available here.
    let downscaled = width.max(height) > MAX_EDGE;
    let pixels = if downscaled {
        pixels.resize(MAX_EDGE, MAX_EDGE, FilterType::Triangle)
    } else {
        pixels
    };
    let preferred = if format == Format::Jpeg {
        Format::Jpeg
    } else {
        Format::Png
    };
    let (out_format, encoded) = encode_with_fallback(&name, &pixels, preferred)?;
    // Animated gif/webp lose their animation when re-encoded.
    let first_frame_only = matches!(format, Format::Gif | Format::WebP);
    Ok(prepared(
        &name,
        pixels,
        out_format,
        encoded,
        (width, height),
        downscaled,
        first_frame_only,
    ))
}

/// Prepare raw RGBA pixels, as a clipboard hands them over.
///
/// The buffer must contain exactly `width * height * 4` bytes in row-major
/// order. The result is always encoded (PNG when it fits, JPEG when that is
/// the only way to stay under the size limit), so there is no pass-through.
pub fn from_rgba(
    name: impl Into<String>,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
) -> Result<Attachment, Error> {
    prepare_rgba(name, width, height, rgba).map(|prepared| prepared.attachment)
}

/// Like [`from_rgba`], but also reports what preparation did.
pub fn prepare_rgba(
    name: impl Into<String>,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
) -> Result<Prepared, Error> {
    let name = name.into();
    if width == 0 || height == 0 {
        return Err(Error::ZeroDimensions);
    }
    let pixel_count = u64::from(width) * u64::from(height);
    if pixel_count > MAX_PIXELS {
        return Err(Error::TooManyPixels {
            width,
            height,
            limit: MAX_PIXELS,
        });
    }
    let expected = pixel_count * 4;
    if rgba.len() as u64 != expected {
        return Err(Error::RgbaLength {
            width,
            height,
            expected,
            actual: rgba.len(),
        });
    }
    let buffer = RgbaImage::from_raw(width, height, rgba).ok_or(Error::RgbaLength {
        width,
        height,
        expected,
        actual: expected as usize,
    })?;
    let pixels = DynamicImage::ImageRgba8(buffer);
    let downscaled = width.max(height) > MAX_EDGE;
    let pixels = if downscaled {
        pixels.resize(MAX_EDGE, MAX_EDGE, FilterType::Triangle)
    } else {
        pixels
    };
    let (out_format, encoded) = encode_with_fallback(&name, &pixels, Format::Png)?;
    Ok(prepared(
        &name,
        pixels,
        out_format,
        encoded,
        (width, height),
        downscaled,
        false,
    ))
}

fn read_file(path: &Path, name: &str) -> Result<Vec<u8>, Error> {
    let io = |source| Error::Io {
        path: name.to_string(),
        source,
    };
    let meta = fs::metadata(path).map_err(io)?;
    check_file(name, &meta)?;
    let file = open_file(path).map_err(io)?;
    // Recheck the opened descriptor: the path may have been swapped between
    // the metadata call and the open.
    let meta = file.metadata().map_err(io)?;
    check_file(name, &meta)?;
    let mut bytes = Vec::new();
    file.take(MAX_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(io)?;
    if bytes.len() as u64 > MAX_INPUT_BYTES {
        return Err(Error::InputTooLarge);
    }
    Ok(bytes)
}

fn check_file(path: &str, meta: &fs::Metadata) -> Result<(), Error> {
    let kind = meta.file_type();
    if kind.is_dir() {
        return Err(Error::Directory {
            path: path.to_string(),
        });
    }
    if !kind.is_file() {
        return Err(Error::NotRegularFile {
            path: path.to_string(),
        });
    }
    if meta.len() > MAX_INPUT_BYTES {
        return Err(Error::InputTooLarge);
    }
    Ok(())
}

#[cfg(unix)]
fn open_file(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    // A non-blocking open keeps a FIFO or device from hanging the caller
    // before its type can be checked on the opened descriptor.
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
}

#[cfg(not(unix))]
fn open_file(path: &Path) -> std::io::Result<File> {
    File::open(path)
}

fn probe(name: &str, bytes: &[u8]) -> Result<(Format, u32, u32), Error> {
    let format = image::guess_format(bytes).map_err(|_| Error::UnrecognizedFormat {
        name: name.to_string(),
    })?;
    if media_type(format).is_none() {
        return Err(Error::UnsupportedFormat {
            format: format_name(format),
        });
    }
    let (width, height) = ImageReader::with_format(Cursor::new(bytes), format)
        .into_dimensions()
        .map_err(|err| Error::Header {
            name: name.to_string(),
            message: err.to_string(),
        })?;
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(Error::TooManyPixels {
            width,
            height,
            limit: MAX_PIXELS,
        });
    }
    Ok((format, width, height))
}

fn encode_with_fallback(
    name: &str,
    pixels: &DynamicImage,
    preferred: Format,
) -> Result<(Format, Vec<u8>), Error> {
    let mut out_format = preferred;
    let mut encoded = encode(pixels, out_format)?;
    if encoded.len() > MAX_RAW_BYTES && out_format == Format::Png {
        // PNG can stay huge at 1568px (e.g. noisy screenshots); JPEG is the
        // only remaining lever.
        out_format = Format::Jpeg;
        encoded = encode(pixels, out_format)?;
    }
    if encoded.len() > MAX_RAW_BYTES {
        return Err(Error::OutputTooLarge {
            name: name.to_string(),
            size: format_size(encoded.len()),
            limit: format_size(MAX_RAW_BYTES),
        });
    }
    Ok((out_format, encoded))
}

fn encode(pixels: &DynamicImage, format: Format) -> Result<Vec<u8>, Error> {
    let mut out = Cursor::new(Vec::new());
    pixels
        .write_to(&mut out, format)
        .map_err(|err| Error::Encode {
            message: err.to_string(),
        })?;
    Ok(out.into_inner())
}

fn prepared(
    name: &str,
    pixels: DynamicImage,
    format: Format,
    encoded: Vec<u8>,
    source: (u32, u32),
    downscaled: bool,
    first_frame_only: bool,
) -> Prepared {
    Prepared {
        attachment: Attachment::new(
            name,
            media_type(format).expect("validated image format"),
            encoded,
        ),
        width: pixels.width(),
        height: pixels.height(),
        source_width: source.0,
        source_height: source.1,
        downscaled,
        reencoded: true,
        first_frame_only,
    }
}

fn media_type(format: Format) -> Option<&'static str> {
    match format {
        Format::Png => Some("image/png"),
        Format::Jpeg => Some("image/jpeg"),
        Format::Gif => Some("image/gif"),
        Format::WebP => Some("image/webp"),
        _ => None,
    }
}

fn format_name(format: Format) -> &'static str {
    match format {
        Format::Jpeg => "jpeg",
        other => other.extensions_str().first().copied().unwrap_or("unknown"),
    }
}

fn format_size(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{}KB", bytes.div_ceil(1024))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image_bytes(width: u32, height: u32, format: Format) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(width, height)
            .write_to(&mut out, format)
            .unwrap();
        out.into_inner()
    }

    fn probe_data(bytes: &[u8]) -> (Format, u32, u32) {
        let reader = ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .unwrap();
        let format = reader.format().unwrap();
        let (width, height) = reader.into_dimensions().unwrap();
        (format, width, height)
    }

    #[test]
    fn a_small_image_passes_through_unchanged() {
        let bytes = image_bytes(4, 2, Format::Png);
        let prepared = prepare_bytes("dir/tiny.png", bytes.clone()).unwrap();
        assert_eq!(prepared.attachment.name.as_deref(), Some("tiny.png"));
        assert_eq!(prepared.attachment.media_type, "image/png");
        assert_eq!(prepared.attachment.data, bytes);
        assert_eq!((prepared.width, prepared.height), (4, 2));
        assert_eq!((prepared.source_width, prepared.source_height), (4, 2));
        assert!(!prepared.downscaled);
        assert!(!prepared.reencoded);
        assert!(!prepared.first_frame_only);
    }

    #[test]
    fn an_oversized_png_is_downscaled_to_the_long_edge_limit() {
        let bytes = image_bytes(2000, 100, Format::Png);
        let prepared = prepare_bytes("wide.png", bytes).unwrap();
        assert!(prepared.downscaled);
        assert!(prepared.reencoded);
        assert!(!prepared.first_frame_only);
        assert_eq!((prepared.source_width, prepared.source_height), (2000, 100));
        assert_eq!(prepared.attachment.media_type, "image/png");
        let (format, width, height) = probe_data(&prepared.attachment.data);
        assert_eq!(format, Format::Png);
        assert_eq!(width, 1568);
        assert!(height <= 79, "aspect ratio broken: {width}x{height}");
        assert_eq!((prepared.width, prepared.height), (width, height));
    }

    #[test]
    fn an_oversized_gif_becomes_a_png_first_frame() {
        let bytes = image_bytes(2000, 8, Format::Gif);
        let prepared = prepare_bytes("banner.gif", bytes).unwrap();
        assert_eq!(prepared.attachment.media_type, "image/png");
        assert!(prepared.downscaled);
        assert!(prepared.first_frame_only);
        assert_eq!(probe_data(&prepared.attachment.data).0, Format::Png);
    }

    #[test]
    fn a_small_gif_keeps_its_bytes_and_animation() {
        let bytes = image_bytes(4, 2, Format::Gif);
        let prepared = prepare_bytes("tiny.gif", bytes.clone()).unwrap();
        assert_eq!(prepared.attachment.media_type, "image/gif");
        assert_eq!(prepared.attachment.data, bytes);
        assert!(!prepared.reencoded);
        assert!(!prepared.first_frame_only);
    }

    #[test]
    fn an_oversized_jpeg_is_downscaled_as_jpeg() {
        let bytes = image_bytes(200, 2000, Format::Jpeg);
        let prepared = prepare_bytes("tall.jpg", bytes).unwrap();
        assert!(prepared.downscaled);
        assert_eq!(prepared.attachment.media_type, "image/jpeg");
        let (format, width, height) = probe_data(&prepared.attachment.data);
        assert_eq!(format, Format::Jpeg);
        assert_eq!(height, 1568);
        assert!(width <= 157, "aspect ratio broken: {width}x{height}");
    }

    #[test]
    fn a_noisy_image_that_is_small_in_pixels_is_reencoded_to_fit_the_byte_limit() {
        // 1100x1100 is within the edge limit, but incompressible pixels make
        // the PNG larger than 3 MiB; JPEG is the fallback that makes it fit.
        let (width, height) = (1100u32, 1100u32);
        let mut noise = Vec::with_capacity((width * height * 3) as usize);
        let mut state = 0x1234_5678u32;
        for _ in 0..width * height * 3 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            noise.push(state as u8);
        }
        let source =
            DynamicImage::ImageRgb8(image::RgbImage::from_raw(width, height, noise).unwrap());
        let mut bytes = Cursor::new(Vec::new());
        source.write_to(&mut bytes, Format::Png).unwrap();
        let bytes = bytes.into_inner();
        assert!(bytes.len() > MAX_RAW_BYTES, "{}", bytes.len());

        let prepared = prepare_bytes("noise.png", bytes).unwrap();
        assert!(!prepared.downscaled);
        assert!(prepared.reencoded);
        assert!(!prepared.first_frame_only);
        assert_eq!(prepared.attachment.media_type, "image/jpeg");
        assert!(prepared.attachment.data.len() <= MAX_RAW_BYTES);
        let (format, width, height) = probe_data(&prepared.attachment.data);
        assert_eq!(format, Format::Jpeg);
        assert_eq!((width, height), (1100, 1100));
    }

    #[test]
    fn corrupt_and_unrecognized_data_are_rejected() {
        let err = from_bytes("notes.png", b"\x89PNG\r\n\x1a\ncorrupt".to_vec()).unwrap_err();
        assert!(err.to_string().contains("image"), "{err}");

        let err = from_bytes("notes.txt", b"hello".to_vec()).unwrap_err();
        assert!(err.to_string().contains("not an image"), "{err}");
    }

    #[test]
    fn an_input_over_fifty_mib_is_rejected_before_decoding() {
        let err = from_bytes("big.png", vec![0; MAX_INPUT_BYTES as usize + 1]).unwrap_err();
        assert_eq!(err.to_string(), "image exceeds 50 MiB");
    }

    #[test]
    fn a_decode_bomb_header_is_refused() {
        // A PNG signature and IHDR that declares 10000x6000 = 60M pixels,
        // over the 50M limit, without any pixel data at all.
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let mut chunk = Vec::new();
        chunk.extend_from_slice(b"IHDR");
        chunk.extend_from_slice(&10_000u32.to_be_bytes());
        chunk.extend_from_slice(&6_000u32.to_be_bytes());
        chunk.extend_from_slice(&[8, 2, 0, 0, 0]);
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(&chunk);
        png.extend_from_slice(&crc32(&chunk).to_be_bytes());
        png.extend_from_slice(&0u32.to_be_bytes());
        png.extend_from_slice(b"IDAT");
        png.extend_from_slice(&crc32(b"IDAT").to_be_bytes());
        png.extend_from_slice(&0u32.to_be_bytes());
        png.extend_from_slice(b"IEND");
        png.extend_from_slice(&crc32(b"IEND").to_be_bytes());
        let err = from_bytes("huge.png", png).unwrap_err();
        assert!(err.to_string().contains("too large to decode"), "{err}");
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    #[test]
    fn rgba_is_encoded_as_a_lossless_png() {
        let rgba = vec![255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 0, 9, 8, 7, 255];
        let prepared = prepare_rgba("pasted image", 2, 2, rgba.clone()).unwrap();
        assert_eq!(prepared.attachment.name.as_deref(), Some("pasted image"));
        assert_eq!(prepared.attachment.media_type, "image/png");
        assert!(prepared.reencoded);
        assert!(!prepared.downscaled);
        assert!(!prepared.first_frame_only);
        assert_eq!((prepared.width, prepared.height), (2, 2));
        let decoded = image::load_from_memory(&prepared.attachment.data)
            .unwrap()
            .to_rgba8();
        assert_eq!((decoded.width(), decoded.height()), (2, 2));
        assert_eq!(decoded.into_raw(), rgba);
    }

    #[test]
    fn oversized_rgba_is_downscaled() {
        let rgba = vec![255; 2000 * 8 * 4];
        let prepared = prepare_rgba("clip.png", 2000, 8, rgba).unwrap();
        assert!(prepared.downscaled);
        assert_eq!(prepared.source_width, 2000);
        assert_eq!(prepared.width, 1568);
        assert!(prepared.height <= 7);
    }

    #[test]
    fn malformed_rgba_is_rejected() {
        assert_eq!(
            from_rgba("x", 0, 2, vec![]).unwrap_err().to_string(),
            "image dimensions must be positive"
        );
        assert_eq!(
            from_rgba("x", 10_000, 6_000, vec![])
                .unwrap_err()
                .to_string(),
            format!("image too large to decode (10000x6000; limit {MAX_PIXELS} pixels)")
        );
        let err = from_rgba("x", 2, 2, vec![0; 15]).unwrap_err().to_string();
        assert!(err.contains("16"), "{err}");
        assert!(err.contains("15"), "{err}");
    }

    #[test]
    fn is_image_recognises_only_supported_signatures() {
        for format in [Format::Png, Format::Jpeg, Format::Gif, Format::WebP] {
            assert!(is_image(&image_bytes(1, 1, format)), "{format:?}");
        }
        assert!(!is_image(b"plain text"));
        assert!(!is_image(b""));
    }

    #[test]
    fn open_loads_a_regular_file_and_bounds_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiny.png");
        let bytes = image_bytes(4, 2, Format::Png);
        fs::write(&path, &bytes).unwrap();
        let attachment = open(&path).unwrap();
        assert_eq!(attachment.name.as_deref(), Some("tiny.png"));
        assert_eq!(attachment.data, bytes);

        let missing = open(dir.path().join("missing.png")).unwrap_err();
        assert!(matches!(missing, Error::Io { .. }), "{missing}");

        let directory = open(dir.path()).unwrap_err();
        assert!(directory.to_string().contains("directory"), "{directory}");

        let big = dir.path().join("big.png");
        File::create(&big)
            .unwrap()
            .set_len(MAX_INPUT_BYTES + 1)
            .unwrap();
        let too_big = open(&big).unwrap_err();
        assert_eq!(too_big.to_string(), "image exceeds 50 MiB");
    }

    #[cfg(unix)]
    #[test]
    fn open_refuses_non_regular_files() {
        let err = open("/dev/null").unwrap_err();
        assert!(err.to_string().contains("only regular files"), "{err}");
    }
}
