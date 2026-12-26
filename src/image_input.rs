//! Prepare Discord image attachments for OpenAI vision and photo edits.

use image::{
    codecs::jpeg::JpegEncoder, DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits,
};
use std::io::Cursor;
use tokio::sync::{Semaphore, SemaphorePermit};

// Local guard for downloading an original before we can inspect or shrink it.
pub const MAX_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;
const MAX_DECODE_BYTES: u64 = 256 * 1024 * 1024;
// The Images edit endpoint requires each input to be strictly smaller than 50 MB.
pub const MAX_EDIT_BYTES: usize = 50_000_000 - 1;
pub const VISION_REQUEST_BYTES: usize = 512_000_000;
const UNREADABLE: &str = "I couldn't read that image. Please attach a valid PNG, JPEG, or WebP.";
const CONVERSION_FAILED: &str = "I couldn't resize that image. Try sending a smaller copy.";

// Reserve space before downloading. Waiting until decode would leave every
// queued request holding the entire Discord upload in memory.
pub async fn processing_slot() -> Result<SemaphorePermit<'static>, &'static str> {
    static SLOTS: Semaphore = Semaphore::const_new(2);
    SLOTS
        .acquire()
        .await
        .map_err(|_| "Image processing is unavailable.")
}

pub fn check_download_size(size: u64) -> Result<(), &'static str> {
    if size == 0 {
        return Err("That image is empty. Please attach the photo again.");
    }
    if size > MAX_DOWNLOAD_BYTES {
        return Err("That image is too large for me to download. Please attach a smaller copy.");
    }
    Ok(())
}

pub fn prepare_url(bytes: &[u8], max_bytes: usize) -> Result<String, &'static str> {
    check_download_size(bytes.len() as u64)?;
    let format = image::guess_format(bytes).map_err(|_| UNREADABLE)?;
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    limits.max_image_height = Some(131_072);
    limits.max_image_width = Some(131_072);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(|_| UNREADABLE)?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 {
        return Err(UNREADABLE);
    }
    let side = vision_side(width, height);
    // Vision accepts still GIFs only. Decode one frame for a static PNG.
    if format != ImageFormat::Gif && bytes.len() <= max_bytes && side == width.max(height) {
        drop(decoder);
        return Ok(crate::forum::data_url(format.to_mime_type(), bytes));
    }
    if decoder.total_bytes() > MAX_DECODE_BYTES {
        return Err(CONVERSION_FAILED);
    }
    let orientation = decoder.orientation().map_err(|_| UNREADABLE)?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(|_| UNREADABLE)?;
    image.apply_orientation(orientation);
    let use_png = format == ImageFormat::Gif || has_transparency(&image);
    fit_image(&image, side, max_bytes, use_png)
}

fn has_transparency(image: &DynamicImage) -> bool {
    // Screenshots often include an entirely opaque alpha channel. In that
    // case JPEG can keep the original resolution without losing transparency.
    match image {
        DynamicImage::ImageRgba8(data) => data.pixels().any(|pixel| pixel[3] != u8::MAX),
        DynamicImage::ImageRgba16(data) => data.pixels().any(|pixel| pixel[3] != u16::MAX),
        DynamicImage::ImageLumaA8(data) => data.pixels().any(|pixel| pixel[1] != u8::MAX),
        DynamicImage::ImageLumaA16(data) => data.pixels().any(|pixel| pixel[1] != u16::MAX),
        _ => image.color().has_alpha(),
    }
}

fn vision_side(width: u32, height: u32) -> u32 {
    // OpenAI counts partial 32-pixel patches on both axes. A plain area
    // estimate can still exceed the 30,000-patch limit for a panorama.
    let long = width.max(height);
    let short = width.min(height);
    let mut low = 1;
    let mut high = long.min(65_535);
    while low < high {
        let side = (low + high).div_ceil(2);
        let other = (u64::from(short) * u64::from(side)).div_ceil(u64::from(long)) as u32;
        if side.div_ceil(32) * other.div_ceil(32) <= 30_000 {
            low = side;
        } else {
            high = side - 1;
        }
    }
    low
}

fn fit_image(
    image: &DynamicImage,
    mut side: u32,
    max_bytes: usize,
    use_png: bool,
) -> Result<String, &'static str> {
    // Re-encode at full resolution first when only the file size is over.
    // If needed, resample from the original and check the actual encoded size.
    for _ in 0..5 {
        let smaller;
        let candidate = if side < image.width().max(image.height()) {
            smaller = image.thumbnail(side, side);
            &smaller
        } else {
            image
        };
        let mut bytes = Vec::new();
        let mime = if use_png {
            candidate
                .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
                .map_err(|_| CONVERSION_FAILED)?;
            "image/png"
        } else {
            candidate
                .write_with_encoder(JpegEncoder::new_with_quality(&mut bytes, 92))
                .map_err(|_| CONVERSION_FAILED)?;
            "image/jpeg"
        };
        if bytes.len() <= max_bytes {
            return Ok(crate::forum::data_url(mime, &bytes));
        }
        if side == 1 {
            break;
        }
        let scale = (max_bytes as f64 / bytes.len() as f64).sqrt() * 0.95;
        side = ((f64::from(side) * scale) as u32).max(1);
    }
    Err(CONVERSION_FAILED)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb_photo(format: ImageFormat) -> Vec<u8> {
        let image = image::RgbImage::from_fn(160, 80, |x, y| {
            image::Rgb([(x * y) as u8, (x + 5 * y) as u8, (7 * x + y) as u8])
        });
        let mut bytes = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut bytes), format)
            .unwrap();
        bytes
    }

    #[test]
    fn photos_that_fit_keep_their_bytes_and_media_type() {
        for (format, prefix) in [
            (ImageFormat::Png, "data:image/png;base64,"),
            (ImageFormat::Jpeg, "data:image/jpeg;base64,"),
            (ImageFormat::WebP, "data:image/webp;base64,"),
        ] {
            let original = rgb_photo(format);
            let url = prepare_url(&original, original.len()).unwrap();
            let copy = crate::plot::base64_decode(url.strip_prefix(prefix).unwrap()).unwrap();
            assert_eq!(copy, original);
        }
    }

    #[test]
    fn oversized_photos_fit_the_byte_budget_without_cropping() {
        for format in [ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::WebP] {
            let original = rgb_photo(format);
            assert!(original.len() > 2500);
            let url = prepare_url(&original, 2500).unwrap();
            let data = url.strip_prefix("data:image/jpeg;base64,").unwrap();
            let bytes = crate::plot::base64_decode(data).unwrap();
            assert!(bytes.len() <= 2500);
            let copy = image::load_from_memory(&bytes).unwrap();
            assert!(copy.height() > 1 && copy.height() < 80);
            assert!(copy.width().abs_diff(2 * copy.height()) <= 1);
        }
    }

    #[test]
    fn an_opaque_png_can_keep_full_resolution_even_with_an_unused_alpha_channel() {
        use rand::{RngCore, SeedableRng};
        let mut random = rand::rngs::StdRng::seed_from_u64(42);
        let pixels = image::RgbaImage::from_fn(200, 100, |_, _| {
            let [r, g, b, _] = random.next_u32().to_le_bytes();
            image::Rgba([r, g, b, 255])
        });
        let mut png = Vec::new();
        pixels
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();
        assert!(png.len() > 50_000);
        let url = prepare_url(&png, 50_000).unwrap();
        let (_, data) = url.split_once(',').unwrap();
        let bytes = crate::plot::base64_decode(data).unwrap();
        assert!(bytes.len() <= 50_000);
        let copy = image::load_from_memory(&bytes).unwrap();
        assert_eq!((copy.width(), copy.height()), (200, 100));
    }

    #[test]
    fn forum_gifs_are_sent_as_a_still_image() {
        let gif = rgb_photo(ImageFormat::Gif);
        let url = prepare_url(&gif, 100_000).unwrap();
        let data = url.strip_prefix("data:image/png;base64,").unwrap();
        let bytes = crate::plot::base64_decode(data).unwrap();
        let copy = image::load_from_memory(&bytes).unwrap();
        assert_eq!((copy.width(), copy.height()), (160, 80));
    }

    #[test]
    fn vision_limits_allow_complete_partial_patches_and_keep_the_long_edge_in_range() {
        // 200 x 150 patches fit exactly. One extra pixel needs another column.
        assert_eq!(vision_side(6400, 4800), 6400);
        assert_eq!(vision_side(6401, 4800), 6400);
        assert_eq!(vision_side(4800, 6401), 6400);
        assert_eq!(vision_side(100_000, 1), 65_535);
        assert_eq!(vision_side(32, 19), 32);
        for (width, height) in [(9000, 6000), (4200, 9800), (64_000, 483)] {
            let side = vision_side(width, height);
            let short = (width.min(height) * side).div_ceil(width.max(height));
            assert!(side.div_ceil(32) * short.div_ceil(32) <= 30_000);
        }
    }

    #[test]
    fn a_wide_image_can_need_resizing_even_when_the_file_is_small() {
        let mut png = Vec::new();
        image::RgbaImage::new(70_000, 2)
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();
        let url = prepare_url(&png, MAX_EDIT_BYTES).unwrap();
        let data = url.strip_prefix("data:image/png;base64,").unwrap();
        let bytes = crate::plot::base64_decode(data).unwrap();
        let copy = image::load_from_memory(&bytes).unwrap();
        assert_eq!((copy.width(), copy.height()), (65_535, 2));
    }

    #[test]
    fn converting_a_phone_photo_applies_the_orientation_before_removing_metadata() {
        use image::ImageEncoder;
        let mut jpeg = Vec::new();
        let mut encoder = JpegEncoder::new(&mut jpeg);
        // Little-endian EXIF orientation 6 rotates a landscape sensor image 90°.
        let exif = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
        encoder.set_exif_metadata(exif.to_vec()).unwrap();
        encoder.encode_image(&image::RgbImage::new(40, 20)).unwrap();
        jpeg.resize(5_000, 0);
        let url = prepare_url(&jpeg, 2_000).unwrap();
        let data = url.strip_prefix("data:image/jpeg;base64,").unwrap();
        let bytes = crate::plot::base64_decode(data).unwrap();
        let copy = image::load_from_memory(&bytes).unwrap();
        assert_eq!((copy.width(), copy.height()), (20, 40));
    }

    #[test]
    fn invalid_or_unconvertible_images_never_become_data_urls() {
        assert!(prepare_url(b"\x89PNG\r\n\x1a\n", 1000).is_err());
        assert!(prepare_url(&rgb_photo(ImageFormat::Jpeg), 1).is_err());
    }
}
