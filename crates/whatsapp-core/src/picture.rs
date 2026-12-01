//! A JPEG WhatsApp will accept as a group or profile picture.
//!
//! The picture IQ carries a JPEG, and the clients send at most 640×640. A wider or taller
//! picture is centre-cropped to a square, then scaled down. HEIF rotation is applied by the
//! HEIC decoder. For the other formats, EXIF orientation is applied before the crop.

use std::io::Cursor;

use image::{
    DynamicImage, ImageDecoder as _, ImageError, ImageReader, Limits, RgbaImage,
    codecs::jpeg::JpegEncoder, imageops::FilterType,
};

/// The largest side WhatsApp's own clients send.
pub const SIDE: u32 = 640;

/// Reject anything larger before decoding it into memory.
const MAX_EDGE: u32 = 8192;

/// WhatsApp stores the JPEG it is given. 85 stays clear at 640 pixels.
const JPEG_QUALITY: u8 = 85;

/// Why a picture could not be prepared.
#[derive(Debug, PartialEq, Eq)]
pub enum PictureError {
    /// The bytes are not a JPEG, PNG, WebP, GIF, BMP, or HEIC this program can read.
    Unreadable,
    /// A side is longer than 8192 pixels.
    TooLarge,
}

impl std::fmt::Display for PictureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable => f.write_str(
                "That isn't a picture this program can read. Use a JPEG, PNG, WebP, GIF, BMP, or HEIC.",
            ),
            Self::TooLarge => write!(
                f,
                "That picture is too large. Use one at most {MAX_EDGE} pixels on a side."
            ),
        }
    }
}

impl std::error::Error for PictureError {}

/// The JPEG to send as a group or profile picture.
///
/// GIF uses the first frame. A HEIC file is decoded with heifer, which applies the HEIF
/// crop, rotation and mirror.
///
/// # Errors
/// The bytes are not a supported picture, or a side is longer than 8192 pixels.
pub fn prepare(bytes: &[u8]) -> Result<Vec<u8>, PictureError> {
    if bytes.is_empty() {
        return Err(PictureError::Unreadable);
    }
    let image = if is_heic(bytes) {
        decode_heic(bytes)?
    } else {
        decode_common(bytes)?
    };
    if image.width() == 0 || image.height() == 0 {
        return Err(PictureError::Unreadable);
    }
    let square = centre_square(&image);
    let fitted = fit(&square);
    encode_jpeg(&fitted)
}

fn is_heic(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return false;
    }
    let declared =
        usize::try_from(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])).unwrap_or(0);
    let end = if declared < 12 {
        bytes.len().min(64)
    } else {
        declared.min(bytes.len())
    };
    bytes[8..end]
        .as_chunks::<4>()
        .0
        .iter()
        .any(|brand| heic_brand(brand))
}

const fn heic_brand(brand: &[u8]) -> bool {
    matches!(
        brand,
        b"heic" | b"heix" | b"hevc" | b"hevx" | b"heim" | b"heis" | b"hevm" | b"hevs"
    )
}

fn decode_heic(bytes: &[u8]) -> Result<DynamicImage, PictureError> {
    // One thread, so a large photo doesn't take every core while a tool call is in progress.
    let options = heifer::Options::new()
        .with_max_threads(1)
        .with_max_pixels(u64::from(MAX_EDGE) * u64::from(MAX_EDGE));
    let decoded = heifer::decode_srgb_rgba8(bytes, &options).map_err(|error| match &error {
        heifer::Error::Invalid(message) if message.contains("too large") => PictureError::TooLarge,
        _ => PictureError::Unreadable,
    })?;
    if decoded.width > MAX_EDGE || decoded.height > MAX_EDGE {
        return Err(PictureError::TooLarge);
    }
    let image = RgbaImage::from_raw(decoded.width, decoded.height, decoded.data)
        .ok_or(PictureError::Unreadable)?;
    Ok(DynamicImage::ImageRgba8(image))
}

fn decode_common(bytes: &[u8]) -> Result<DynamicImage, PictureError> {
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| PictureError::Unreadable)?;
    let mut decoder = reader.into_decoder().map_err(|error| classify(&error))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_EDGE);
    limits.max_image_height = Some(MAX_EDGE);
    decoder
        .set_limits(limits)
        .map_err(|error| classify(&error))?;
    // JPEG and WebP report EXIF here. PNG does too when it carries an eXIf chunk.
    // The HEIC path does not use this: heifer has already applied HEIF rotation.
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).map_err(|error| classify(&error))?;
    image.apply_orientation(orientation);
    Ok(image)
}

const fn classify(error: &ImageError) -> PictureError {
    match error {
        ImageError::Limits(_) => PictureError::TooLarge,
        _ => PictureError::Unreadable,
    }
}

fn centre_square(image: &DynamicImage) -> DynamicImage {
    let width = image.width();
    let height = image.height();
    let side = width.min(height);
    let x = (width - side) / 2;
    let y = (height - side) / 2;
    image.crop_imm(x, y, side, side)
}

fn fit(image: &DynamicImage) -> DynamicImage {
    if image.width() <= SIDE && image.height() <= SIDE {
        image.clone()
    } else {
        image.resize_exact(SIDE, SIDE, FilterType::Lanczos3)
    }
}

fn encode_jpeg(image: &DynamicImage) -> Result<Vec<u8>, PictureError> {
    let mut bytes = Vec::new();
    JpegEncoder::new_with_quality(&mut bytes, JPEG_QUALITY)
        .encode_image(image)
        .map_err(|_| PictureError::Unreadable)?;
    if bytes.is_empty() {
        return Err(PictureError::Unreadable);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use image::{Delay, Frame, GenericImageView as _, ImageFormat, Rgb, RgbImage, Rgba};

    use super::*;

    fn stripe() -> DynamicImage {
        let mut image = RgbImage::new(32, 16);
        for (x, _y, pixel) in image.enumerate_pixels_mut() {
            *pixel = if x < 8 {
                Rgb([255, 0, 0])
            } else if x < 24 {
                Rgb([0, 255, 0])
            } else {
                Rgb([0, 0, 255])
            };
        }
        DynamicImage::ImageRgb8(image)
    }

    fn encode(image: &DynamicImage, format: ImageFormat) -> Vec<u8> {
        let mut bytes = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut bytes), format)
            .unwrap();
        bytes
    }

    fn decoded(jpeg: &[u8]) -> DynamicImage {
        assert!(jpeg.starts_with(&[0xFF, 0xD8, 0xFF]), "not a jpeg");
        image::load_from_memory(jpeg).unwrap()
    }

    fn near(pixel: image::Rgba<u8>, expected: [u8; 3]) {
        for (got, want) in pixel.0[..3].iter().zip(expected) {
            assert!(u8::abs_diff(*got, want) < 24, "{pixel:?} vs {expected:?}");
        }
    }

    fn centre_is_green(jpeg: &[u8]) {
        let image = decoded(jpeg);
        assert!(image.width() <= SIDE && image.height() <= SIDE);
        assert_eq!(image.width(), image.height());
        assert_eq!(image.width(), 16, "the short side, not scaled up");
        let mid = image.width() / 2;
        near(image.get_pixel(mid, mid), [0, 255, 0]);
    }

    #[test]
    fn each_format_is_centre_cropped_to_a_jpeg() {
        for format in [
            ImageFormat::Png,
            ImageFormat::Jpeg,
            ImageFormat::WebP,
            ImageFormat::Gif,
            ImageFormat::Bmp,
        ] {
            let jpeg = prepare(&encode(&stripe(), format)).unwrap();
            centre_is_green(&jpeg);
        }
    }

    #[test]
    fn a_gif_uses_its_first_frame() {
        let first = image::RgbaImage::from_pixel(8, 8, Rgba([0, 255, 0, 255]));
        let second = image::RgbaImage::from_pixel(8, 8, Rgba([255, 0, 0, 255]));
        let mut bytes = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut bytes);
            encoder.encode_frame(Frame::new(first)).unwrap();
            encoder
                .encode_frame(Frame::from_parts(
                    second,
                    0,
                    0,
                    Delay::from_numer_denom_ms(100, 1),
                ))
                .unwrap();
        }
        let image = decoded(&prepare(&bytes).unwrap());
        near(image.get_pixel(4, 4), [0, 255, 0]);
    }

    #[test]
    fn heic_is_centre_cropped_the_same_way() {
        let (width, height, rgba) = {
            let image = stripe().to_rgba8();
            (image.width(), image.height(), image.into_raw())
        };
        let heic = heifer::encode_rgba8_with_format(
            width,
            height,
            &rgba,
            heifer::EncodeFormat::Lossless,
            &heifer::EncodeOptions::new().with_max_threads(1),
        )
        .unwrap();
        assert!(is_heic(&heic));
        centre_is_green(&prepare(&heic).unwrap());
    }

    #[test]
    fn exif_orientation_is_applied_before_the_crop() {
        let mut image = RgbImage::new(16, 16);
        for (x, _y, pixel) in image.enumerate_pixels_mut() {
            *pixel = if x < 8 {
                Rgb([255, 0, 0])
            } else {
                Rgb([0, 0, 255])
            };
        }
        let jpeg = encode(&DynamicImage::ImageRgb8(image), ImageFormat::Jpeg);
        let turned = with_orientation_6(&jpeg);
        let out = decoded(&prepare(&turned).unwrap());
        assert_eq!((out.width(), out.height()), (16, 16));
        // Orientation 6 is 90° clockwise, so the old left side is the new top
        // and the old right side is the new bottom.
        near(out.get_pixel(2, 2), [255, 0, 0]);
        near(out.get_pixel(2, 14), [0, 0, 255]);
    }

    #[test]
    fn a_picture_larger_than_640_is_scaled_down_and_a_small_one_is_not() {
        let big = DynamicImage::ImageRgb8(RgbImage::from_pixel(641, 700, Rgb([255, 0, 0])));
        let scaled = decoded(&prepare(&encode(&big, ImageFormat::Png)).unwrap());
        assert_eq!((scaled.width(), scaled.height()), (SIDE, SIDE));
        near(scaled.get_pixel(10, 10), [255, 0, 0]);

        let small = DynamicImage::ImageRgb8(RgbImage::from_pixel(12, 12, Rgb([0, 0, 255])));
        let kept = decoded(&prepare(&encode(&small, ImageFormat::Png)).unwrap());
        assert_eq!((kept.width(), kept.height()), (12, 12));
    }

    #[test]
    fn an_unreadable_file_and_an_oversized_one_are_refused() {
        let unreadable = prepare(b"hello").unwrap_err();
        assert_eq!(unreadable, PictureError::Unreadable);
        assert!(unreadable.to_string().contains("JPEG"));

        let huge = DynamicImage::ImageRgb8(RgbImage::new(MAX_EDGE + 1, 1));
        let too_large = prepare(&encode(&huge, ImageFormat::Png)).unwrap_err();
        assert_eq!(too_large, PictureError::TooLarge);
        assert!(too_large.to_string().contains("8192"));
    }

    fn with_orientation_6(jpeg: &[u8]) -> Vec<u8> {
        let tiff = [
            0x49, 0x49, 0x2A, 0x00, 0x08, 0x00, 0x00, 0x00, 0x01, 0x00, 0x12, 0x01, 0x03, 0x00,
            0x01, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let payload = 6 + tiff.len();
        let mut out = Vec::new();
        out.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE1]);
        out.extend_from_slice(&u16::try_from(payload + 2).unwrap().to_be_bytes());
        out.extend_from_slice(b"Exif\0\0");
        out.extend_from_slice(&tiff);
        out.extend_from_slice(&jpeg[2..]);
        out
    }
}
