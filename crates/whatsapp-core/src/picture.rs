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
    // A flat colour from ffmpeg gets Huffman tables of one AC symbol, and
    // WhatsApp answers 406. This encoder writes the standard tables.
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
        assert_sent_jpeg(jpeg);
    }

    /// Baseline SOF0, three 1×1 components, and full AC Huffman tables.
    fn assert_sent_jpeg(jpeg: &[u8]) {
        let shape = jpeg_shape(jpeg);
        assert_eq!(shape.sof, 0xC0, "baseline, not progressive");
        assert_eq!(shape.components, vec![(1, 1), (1, 1), (1, 1)]);
        assert!(
            shape.ac_symbols.len() >= 2 && shape.ac_symbols.iter().all(|count| *count > 16),
            "standard Huffman tables, not a one-symbol table: {:?}",
            shape.ac_symbols
        );
    }

    struct JpegShape {
        sof: u8,
        width: u32,
        height: u32,
        components: Vec<(u8, u8)>,
        ac_symbols: Vec<u16>,
    }

    fn jpeg_shape(bytes: &[u8]) -> JpegShape {
        let mut index = 2;
        let mut sof = 0;
        let mut width = 0;
        let mut height = 0;
        let mut components = Vec::new();
        let mut ac_symbols = Vec::new();
        while index + 3 < bytes.len() {
            if bytes[index] != 0xFF {
                break;
            }
            while index < bytes.len() && bytes[index] == 0xFF {
                index += 1;
            }
            if index >= bytes.len() {
                break;
            }
            let marker = bytes[index];
            index += 1;
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
                continue;
            }
            if index + 1 >= bytes.len() {
                break;
            }
            let length = usize::from(u16::from_be_bytes([bytes[index], bytes[index + 1]]));
            if length < 2 || index + length > bytes.len() {
                break;
            }
            let body = &bytes[index + 2..index + length];
            if marker == 0xC0 || marker == 0xC2 {
                sof = marker;
                height = u32::from(u16::from_be_bytes([body[1], body[2]]));
                width = u32::from(u16::from_be_bytes([body[3], body[4]]));
                let count = usize::from(body[5]);
                components = (0..count)
                    .map(|component| {
                        let sampling = body[6 + component * 3 + 1];
                        (sampling >> 4, sampling & 0x0F)
                    })
                    .collect();
            }
            if marker == 0xC4 {
                let mut offset = 0;
                while offset + 16 < body.len() {
                    let class = body[offset] >> 4;
                    let symbols: u16 = body[offset + 1..offset + 17]
                        .iter()
                        .map(|count| u16::from(*count))
                        .sum();
                    if class == 1 {
                        ac_symbols.push(symbols);
                    }
                    offset += 17 + usize::from(symbols);
                }
            }
            index += length;
        }
        JpegShape {
            sof,
            width,
            height,
            components,
            ac_symbols,
        }
    }

    #[test]
    fn a_flat_jpeg_whatsapp_refused_is_sent_as_a_normal_baseline_jpeg() {
        let original = include_bytes!("../fixtures/flat-group.jpg");
        let before = jpeg_shape(original);
        assert_eq!((before.width, before.height), (640, 640));
        assert!(
            before.ac_symbols.iter().any(|count| *count <= 1),
            "the fixture is the flat file, with a one-symbol AC table"
        );
        let sent = prepare(original).unwrap();
        assert_ne!(sent.as_slice(), original.as_slice());
        let after = jpeg_shape(&sent);
        assert_eq!((after.width, after.height), (640, 640));
        assert_sent_jpeg(&sent);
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
