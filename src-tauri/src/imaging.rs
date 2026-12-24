//! Reads and writes images the way sharp did: 8-bit sRGB output, metadata removed, EXIF rotation only applied to
//! thumbnails, and quality 80 for cropped JPEG and WebP files.

use crate::crop_settings::Region;
use crate::error::{AppError, Result};
use crate::node_compat::extname;
use fast_image_resize as fir;
use image::metadata::Orientation;
use image::{
    DynamicImage, GenericImageView, ImageDecoder, ImageFormat, ImageReader, RgbImage, RgbaImage,
};
use std::fs;
use std::io::Cursor;
use std::path::Path;

pub const THUMBNAIL_WIDTH: u32 = 480;
pub const THUMBNAIL_HEIGHT: u32 = 270;
const CROP_QUALITY: u8 = 80;
const THUMBNAIL_QUALITY: f32 = 78.0;

/// Whether the file name has an extension the app can crop.
pub fn is_supported(filename: &str) -> bool {
    matches!(
        extname(filename).to_lowercase().as_str(),
        ".png" | ".jpg" | ".jpeg" | ".webp"
    )
}

/// 8-bit pixels with or without transparency, plus how the camera was held.
pub struct Decoded {
    pub image: DynamicImage,
    orientation: Orientation,
}

fn reader(bytes: &[u8]) -> Result<ImageReader<Cursor<&[u8]>>> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(2 * 1024 * 1024 * 1024);
    reader.limits(limits);
    if reader.format().is_none() {
        return Err("Input file contains unsupported image format".into());
    }
    Ok(reader)
}

/// Width and height as stored, before any EXIF rotation. Reads the start of the file only.
pub fn dimensions(path: &Path) -> Result<(u32, u32)> {
    let reader = ImageReader::open(path)?.with_guessed_format()?;
    if reader.format().is_none() {
        return Err("Input file contains unsupported image format".into());
    }
    Ok(reader.into_dimensions()?)
}

/// 16-bit samples keep their high byte, like libvips, instead of being rounded.
fn to_8_bit(image: DynamicImage) -> DynamicImage {
    let alpha = image.color().has_alpha();
    match image {
        DynamicImage::ImageRgb8(_) | DynamicImage::ImageRgba8(_) => image,
        DynamicImage::ImageLuma16(_)
        | DynamicImage::ImageLumaA16(_)
        | DynamicImage::ImageRgb16(_)
        | DynamicImage::ImageRgba16(_) => {
            let (width, height) = image.dimensions();
            if alpha {
                let samples = image.into_rgba16().into_raw();
                let samples = samples
                    .into_iter()
                    .map(|value| (value >> 8) as u8)
                    .collect();
                DynamicImage::ImageRgba8(RgbaImage::from_raw(width, height, samples).expect("size"))
            } else {
                let samples = image.into_rgb16().into_raw();
                let samples = samples
                    .into_iter()
                    .map(|value| (value >> 8) as u8)
                    .collect();
                DynamicImage::ImageRgb8(RgbImage::from_raw(width, height, samples).expect("size"))
            }
        }
        _ if alpha => DynamicImage::ImageRgba8(image.into_rgba8()),
        _ => DynamicImage::ImageRgb8(image.into_rgb8()),
    }
}

/// Converts pixels with an embedded colour profile to sRGB. An unusable profile is ignored.
fn to_srgb(image: &mut DynamicImage, profile: &[u8]) -> Option<()> {
    let source = moxcms::ColorProfile::new_from_slice(profile).ok()?;
    if source.color_space != moxcms::DataColorSpace::Rgb {
        return None;
    }
    let layout = if image.color().has_alpha() {
        moxcms::Layout::Rgba
    } else {
        moxcms::Layout::Rgb
    };
    let options = moxcms::TransformOptions::default();
    let transform = source
        .create_transform_8bit(layout, &moxcms::ColorProfile::new_srgb(), layout, options)
        .ok()?;
    let row = image.width() as usize * usize::from(image.color().channel_count());
    let mut converted = vec![0; image.as_bytes().len()];
    for (from, to) in image.as_bytes().chunks(row).zip(converted.chunks_mut(row)) {
        transform.transform(from, to).ok()?;
    }
    let (width, height) = image.dimensions();
    *image = if image.color().has_alpha() {
        DynamicImage::ImageRgba8(RgbaImage::from_raw(width, height, converted)?)
    } else {
        DynamicImage::ImageRgb8(RgbImage::from_raw(width, height, converted)?)
    };
    Some(())
}

/// Decodes a still WebP image with libwebp itself. `None` for an animation.
fn decode_webp(bytes: &[u8]) -> Option<DynamicImage> {
    use libwebp_sys as webp;
    // SAFETY: `features` is plain data, and each decoder gets the length of `bytes` and of its own output buffer.
    unsafe {
        let mut features: webp::WebPBitstreamFeatures = std::mem::zeroed();
        if webp::WebPGetFeatures(bytes.as_ptr(), bytes.len(), &mut features)
            != webp::VP8StatusCode::VP8_STATUS_OK
            || features.has_animation != 0
        {
            return None;
        }
        let (width, height) = (features.width as u32, features.height as u32);
        let channels = if features.has_alpha != 0 { 4 } else { 3 };
        let stride = width as usize * channels;
        let mut pixels = vec![0_u8; stride * height as usize];
        let decode = if channels == 4 {
            webp::WebPDecodeRGBAInto
        } else {
            webp::WebPDecodeRGBInto
        };
        let decoded = decode(
            bytes.as_ptr(),
            bytes.len(),
            pixels.as_mut_ptr(),
            pixels.len(),
            stride as i32,
        );
        if decoded.is_null() {
            return None;
        }
        if channels == 4 {
            RgbaImage::from_raw(width, height, pixels).map(DynamicImage::ImageRgba8)
        } else {
            RgbImage::from_raw(width, height, pixels).map(DynamicImage::ImageRgb8)
        }
    }
}

pub fn decode(path: &Path) -> Result<Decoded> {
    let bytes = fs::read(path)?;
    let reader = reader(&bytes)?;
    let format = reader.format();
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let profile = decoder.icc_profile().ok().flatten();
    let webp = (format == Some(ImageFormat::WebP))
        .then(|| decode_webp(&bytes))
        .flatten();
    let mut image = match webp {
        Some(image) => image,
        None => to_8_bit(DynamicImage::from_decoder(decoder)?),
    };
    if let Some(profile) = profile {
        to_srgb(&mut image, &profile);
    }
    Ok(Decoded { image, orientation })
}

fn encode_webp(image: &DynamicImage, quality: f32) -> Result<Vec<u8>> {
    use libwebp_sys as webp;
    let failed = || AppError::from("The WebP image could not be encoded");
    let (width, height) = image.dimensions();
    let channels = i32::from(image.color().channel_count());
    let stride = width as i32 * channels;
    // SAFETY: the structures are set up by libwebp's own functions, `pixels` outlives the import that copies it, and
    // both the picture and the writer are freed exactly once.
    unsafe {
        let mut config: webp::WebPConfig = std::mem::zeroed();
        let mut picture: webp::WebPPicture = std::mem::zeroed();
        let mut writer: webp::WebPMemoryWriter = std::mem::zeroed();
        if !webp::WebPInitConfig(&mut config) || !webp::WebPPictureInit(&mut picture) {
            return Err(failed());
        }
        config.quality = quality;
        config.method = 4;
        config.alpha_quality = 100;
        picture.width = width as i32;
        picture.height = height as i32;
        let pixels = image.as_bytes().as_ptr();
        let imported = if channels == 4 {
            webp::WebPPictureImportRGBA(&mut picture, pixels, stride)
        } else {
            webp::WebPPictureImportRGB(&mut picture, pixels, stride)
        };
        webp::WebPMemoryWriterInit(&mut writer);
        picture.writer = Some(webp::WebPMemoryWrite);
        picture.custom_ptr = (&raw mut writer).cast();
        let encoded = imported != 0 && webp::WebPEncode(&config, &mut picture) != 0;
        let result = if encoded {
            Ok(std::slice::from_raw_parts(writer.mem, writer.size).to_vec())
        } else {
            Err(failed())
        };
        webp::WebPPictureFree(&mut picture);
        webp::WebPMemoryWriterClear(&mut writer);
        result
    }
}

/// JPEG has no transparency, so transparent areas become black, as with sharp.
fn without_alpha(image: &DynamicImage) -> RgbImage {
    let DynamicImage::ImageRgba8(image) = image else {
        return image.to_rgb8();
    };
    RgbImage::from_fn(image.width(), image.height(), |x, y| {
        let [red, green, blue, alpha] = image.get_pixel(x, y).0;
        let over = |value: u8| ((u32::from(value) * u32::from(alpha) + 127) / 255) as u8;
        image::Rgb([over(red), over(green), over(blue)])
    })
}

fn encode_jpeg(image: &DynamicImage) -> Result<Vec<u8>> {
    let failed = |error: jpeg_encoder::EncodingError| AppError::from(error.to_string());
    let size = |value: u32| {
        u16::try_from(value).map_err(|_| AppError::from("The image is too large for a JPEG file"))
    };
    let pixels = without_alpha(image);
    let mut output = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut output, CROP_QUALITY);
    encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_2_0);
    // The default keeps one colour sample out of four, which leaves coloured edges ragged.
    encoder.set_chroma_subsampling_method(jpeg_encoder::ChromaSubsamplingMethod::Average);
    encoder.set_optimized_huffman_tables(true);
    encoder
        .encode(
            pixels.as_raw(),
            size(pixels.width())?,
            size(pixels.height())?,
            jpeg_encoder::ColorType::Rgb,
        )
        .map_err(failed)?;
    Ok(output)
}

pub fn encode_png(image: &DynamicImage) -> Result<Vec<u8>> {
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    let mut output = Vec::new();
    image.write_with_encoder(PngEncoder::new_with_quality(
        &mut output,
        CompressionType::Default,
        FilterType::NoFilter,
    ))?;
    Ok(output)
}

/// Saves one region of `source` to `target` in the format of the target's file extension.
pub fn crop_to_file(source: &Path, region: Region, target: &Path) -> Result<()> {
    let image =
        decode(source)?
            .image
            .crop_imm(region.left, region.top, region.width, region.height);
    let name = target.to_string_lossy();
    let bytes = match extname(&name).to_lowercase().as_str() {
        ".jpg" | ".jpeg" => encode_jpeg(&image)?,
        ".webp" => encode_webp(&image, f32::from(CROP_QUALITY))?,
        _ => encode_png(&image)?,
    };
    fs::write(target, bytes)?;
    Ok(())
}

/// The size that fits in 480x270 without enlarging.
fn thumbnail_size(width: u32, height: u32) -> (u32, u32) {
    let factor = (f64::from(width) / f64::from(THUMBNAIL_WIDTH))
        .max(f64::from(height) / f64::from(THUMBNAIL_HEIGHT))
        .max(1.0);
    let scaled = |value: u32| ((f64::from(value) / factor).round() as u32).max(1);
    (scaled(width), scaled(height))
}

pub fn thumbnail(path: &Path) -> Result<Vec<u8>> {
    let Decoded {
        mut image,
        orientation,
    } = decode(path)?;
    image.apply_orientation(orientation);
    let (width, height) = thumbnail_size(image.width(), image.height());
    if (width, height) != image.dimensions() {
        let mut resized = DynamicImage::new(width, height, image.color());
        let options = fir::ResizeOptions::new()
            .resize_alg(fir::ResizeAlg::Convolution(fir::FilterType::Lanczos3));
        fir::Resizer::new()
            .resize(&image, &mut resized, &options)
            .map_err(|error| AppError::from(error.to_string()))?;
        image = resized;
    }
    encode_webp(&image, THUMBNAIL_QUALITY)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::path::PathBuf;

    fn fixtures() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
    }

    fn manifest() -> Value {
        serde_json::from_str(&fs::read_to_string(fixtures().join("manifest.json")).unwrap())
            .unwrap()
    }

    /// Average and largest difference per colour value, weighted by opacity.
    fn difference(first: &DynamicImage, second: &DynamicImage) -> (f64, u8) {
        assert_eq!(first.dimensions(), second.dimensions());
        assert_eq!(first.color(), second.color());
        let (first, second) = (first.to_rgba8(), second.to_rgba8());
        let mut total = 0_u64;
        let mut largest = 0;
        for (one, two) in first.pixels().zip(second.pixels()) {
            let opacity = |pixel: &image::Rgba<u8>, index: usize| {
                (u32::from(pixel[index]) * u32::from(pixel[3]) / 255) as u8
            };
            for index in 0..3 {
                let distance = opacity(one, index).abs_diff(opacity(two, index));
                total += u64::from(distance);
                largest = largest.max(distance);
            }
            largest = largest.max(one[3].abs_diff(two[3]));
        }
        let count = u64::from(first.width()) * u64::from(first.height()) * 3;
        (total as f64 / count as f64, largest)
    }

    /// Quantisation tables of a JPEG file, which are fixed by its quality.
    fn quantisation(bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut tables = Vec::new();
        let mut position = 2;
        while bytes[position + 1] != 0xDA {
            let length = usize::from(bytes[position + 2]) << 8 | usize::from(bytes[position + 3]);
            if bytes[position + 1] == 0xDB {
                for table in bytes[position + 4..position + 2 + length].chunks(65) {
                    tables.push(table.to_vec());
                }
            }
            position += 2 + length;
        }
        tables.sort();
        tables
    }

    #[test]
    fn recognises_the_supported_formats() {
        for name in ["shot.png", "shot.JPG", "shot.jpeg", "shot.webp"] {
            assert!(is_supported(name));
        }
        for name in [
            "shot.bmp",
            "shot.gif",
            "desktop.ini",
            "Thumbs.db",
            ".png",
            "capture.tmp",
        ] {
            assert!(!is_supported(name));
        }
    }

    /// The expected files were made by sharp 0.34.5 inside the Electron 2.0.2 app.
    #[test]
    fn crops_match_sharp() {
        let manifest = manifest();
        let region: Region = serde_json::from_value(manifest["region"].clone()).unwrap();
        let output = tempfile::tempdir().unwrap();
        for case in manifest["crop"].as_array().unwrap() {
            let input = case["input"].as_str().unwrap();
            let source = fixtures().join("crop").join(input);
            let expected_path = fixtures()
                .join("crop")
                .join(case["expected"].as_str().unwrap());
            let (width, height) = dimensions(&source).unwrap();
            assert_eq!(width, case["width"], "{input}");
            assert_eq!(height, case["height"], "{input}");

            let target = output.path().join(input);
            crop_to_file(&source, region, &target).unwrap();
            let (bytes, expected_bytes) = (
                fs::read(&target).unwrap(),
                fs::read(&expected_path).unwrap(),
            );
            assert_eq!(
                image::guess_format(&bytes).unwrap(),
                image::guess_format(&expected_bytes).unwrap(),
                "{input}"
            );
            let (actual, expected) = (decode(&target).unwrap(), decode(&expected_path).unwrap());
            let (average, largest) = difference(&actual.image, &expected.image);
            println!(
                "{input}: average {average:.3}, largest {largest}, {} bytes (sharp {})",
                bytes.len(),
                expected_bytes.len()
            );
            assert_eq!(actual.orientation, Orientation::NoTransforms, "{input}");
            // CMYK is only checked for size and format: sharp converts it with a print profile.
            if input == "cmyk.jpg" {
                continue;
            }
            // These two have a colour profile, and converting it rounds slightly differently.
            let allowed = match input {
                "p3.png" | "exif3.png" => (0.5, 3),
                _ if input.ends_with(".png") => (0.0, 0),
                _ => (1.0, 24),
            };
            assert!(
                average <= allowed.0 && largest <= allowed.1,
                "{input}: {average} {largest}"
            );
            if input.ends_with(".jpg") || input.ends_with(".jpeg") {
                assert_eq!(
                    quantisation(&bytes),
                    quantisation(&expected_bytes),
                    "{input}"
                );
            }
        }
    }

    #[test]
    fn thumbnails_match_sharp() {
        for case in manifest()["thumb"].as_array().unwrap() {
            let input = case["input"].as_str().unwrap();
            let folder = fixtures().join("thumb");
            let actual = decode_webp(&thumbnail(&folder.join(input)).unwrap()).unwrap();
            let expected = fs::read(folder.join(case["expected"].as_str().unwrap())).unwrap();
            let (average, largest) = difference(&actual, &decode_webp(&expected).unwrap());
            println!("{input}: average {average:.3}, largest {largest}");
            // The pixels before compression are the same to within rounding. The rest is compression noise.
            assert!(
                average < 5.0 && largest < 48,
                "{input}: {average} {largest}"
            );
        }
    }

    #[test]
    fn reports_files_that_are_not_images() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("shot.png");
        fs::write(&path, "not an image").unwrap();
        assert!(dimensions(&path).is_err());
        assert!(thumbnail(&path).is_err());
    }
}
