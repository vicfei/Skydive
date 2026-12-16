//! A frame as a vision model takes it: a JPEG, and no larger than it can use.

use jpeg_encoder::{ColorType, Encoder};

/// A frame, encoded and ready to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// Encodes RGBA8 pixels, row-major, as a JPEG. No side of what is sent is
/// longer than `max_side`: the frame is scaled down by a whole-number factor,
/// averaging the pixels it merges. The coordinates a model answers in are
/// relative to the whole frame, so scaling changes nothing it says.
pub fn encode(
    pixels: &[u8],
    width: u32,
    height: u32,
    max_side: u32,
    quality: u8,
) -> Result<Picture, String> {
    if width == 0 || height == 0 || pixels.len() != (width * height * 4) as usize {
        return Err(format!(
            "a frame of {width}x{height} does not come in {} bytes",
            pixels.len()
        ));
    }
    let factor = if max_side > 0 {
        width.max(height).div_ceil(max_side)
    } else {
        1
    };
    // never so much that a side would vanish
    let factor = factor.max(1).min(width.min(height));
    let (scaled, width, height) = if factor > 1 {
        (
            merge(pixels, width, height, factor),
            width / factor,
            height / factor,
        )
    } else {
        (pixels.to_vec(), width, height)
    };
    let mut jpeg = Vec::new();
    Encoder::new(&mut jpeg, quality.clamp(1, 100))
        .encode(
            &scaled,
            u16::try_from(width).map_err(|_| "the frame is too wide".to_owned())?,
            u16::try_from(height).map_err(|_| "the frame is too high".to_owned())?,
            ColorType::Rgba,
        )
        .map_err(|error| format!("the frame could not be encoded: {error}"))?;
    Ok(Picture {
        jpeg,
        width,
        height,
    })
}

/// Averages each `factor` by `factor` block of pixels into one.
fn merge(pixels: &[u8], width: u32, height: u32, factor: u32) -> Vec<u8> {
    let count = factor * factor;
    let step = usize::try_from(factor).expect("a scale factor is a usize");
    let mut out = Vec::with_capacity(((width / factor) * (height / factor) * 4) as usize);
    for y in (0..=height.saturating_sub(factor)).step_by(step) {
        for x in (0..=width.saturating_sub(factor)).step_by(step) {
            let mut sums = [0u32; 3];
            for dy in 0..factor {
                let row = ((y + dy) * width + x) as usize * 4;
                for dx in 0..factor {
                    let pixel = row + dx as usize * 4;
                    for channel in 0..3 {
                        sums[channel] += u32::from(pixels[pixel + channel]);
                    }
                }
            }
            // the mean of bytes is a byte
            #[allow(
                clippy::cast_possible_truncation,
                reason = "the mean of bytes is a byte"
            )]
            out.extend(sums.map(|sum| (sum / count) as u8));
            out.push(255);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_becomes_a_jpeg_of_the_size_it_was_scaled_to() {
        // four quadrants: red, green, blue, white
        let mut pixels = Vec::new();
        for y in 0..64u32 {
            for x in 0..64u32 {
                let colour = match (y < 32, x < 32) {
                    (true, true) => [255, 0, 0],
                    (true, false) => [0, 255, 0],
                    (false, true) => [0, 0, 255],
                    (false, false) => [255, 255, 255],
                };
                pixels.extend_from_slice(&colour);
                pixels.push(255);
            }
        }
        let as_is = encode(&pixels, 64, 64, 0, 90).unwrap();
        assert_eq!((as_is.width, as_is.height), (64, 64));
        // a JPEG begins and ends with its markers
        assert_eq!(&as_is.jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(&as_is.jpeg[as_is.jpeg.len() - 2..], &[0xFF, 0xD9]);

        let small = encode(&pixels, 64, 64, 16, 90).unwrap();
        assert_eq!((small.width, small.height), (16, 16));
        assert!(small.jpeg.len() < as_is.jpeg.len());
    }

    #[test]
    fn merging_averages_what_it_merges() {
        let pixels: Vec<u8> = [0u8, 0, 0, 255, 255, 255, 255, 255].repeat(2);
        let merged = merge(&pixels, 2, 1, 2);
        assert_eq!(merged, vec![127, 127, 127, 255]);
    }

    #[test]
    fn a_frame_that_does_not_add_up_is_refused_by_name() {
        let error = encode(&[0; 8], 4, 4, 0, 90).unwrap_err();
        assert!(error.contains("does not come in"), "{error}");
    }
}
