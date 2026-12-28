//! Compare delivered observations for the advisory only. Image delivery and
//! completion still use encoded bytes and the current frame sequence.
use super::{FramePacket, TaskContext, WorkingMemory};
use crate::steer::{ActiveSteerGuard, wait_urgent_steer};
use image::codecs::{jpeg::JpegDecoder, png::PngDecoder, webp::WebPDecoder};
use image::{DynamicImage, ImageDecoder, Limits};
use omni_cua_capture::EncodedFrameImage;
use std::io::Cursor;
use std::sync::Arc;

pub(super) struct Sample {
    source: EncodedFrameImage,
    pixels: DynamicImage,
}

pub(crate) enum PixelInterrupt {
    UrgentSteer,
    Terminated,
}

impl TaskContext<'_> {
    pub(super) fn previous_image<'mem>(
        &self,
        memory: &'mem WorkingMemory,
        frame: &FramePacket,
    ) -> Option<&'mem omni_cua_model::ModelImage> {
        // The capture diff is relative to a device frame, which may never
        // have reached the model. Compare with the last image in its context.
        if self.completion.frame_size(&self.active_display_id) != Some((frame.width, frame.height))
        {
            return None;
        }
        let (_, prev) = memory.turn_images.iter().max_by_key(|(k, _)| *k)?;
        (!prev.bytes.is_empty()).then_some(prev)
    }

    // Use exactly the same reuse rule for get_current_screen and delivery.
    pub(crate) fn reusable_image(
        &self,
        memory: &WorkingMemory,
        frame: &FramePacket,
        image: &EncodedFrameImage,
    ) -> Option<omni_cua_model::ModelImage> {
        let prev = self.previous_image(memory, frame)?;
        (image.mime_type == prev.mime_type && image.bytes == prev.bytes).then(|| prev.clone())
    }

    pub(crate) async fn repeated_pixels(
        &mut self,
        steer: &mut ActiveSteerGuard,
        memory: &WorkingMemory,
        frame: &FramePacket,
        image: &EncodedFrameImage,
    ) -> Result<bool, PixelInterrupt> {
        let Some(prev) = self.previous_image(memory, frame) else {
            return Ok(false);
        };
        if image.mime_type == prev.mime_type && image.bytes == prev.bytes {
            return Ok(true);
        }
        let size = (frame.width, frame.height);
        // A query, display switch or context compaction can change the last
        // image without going through this comparison. Bind the cache to it.
        let cached = self.pixel_cache.take().filter(|entry| {
            (entry.pixels.width(), entry.pixels.height()) == size
                && entry.source.mime_type == prev.mime_type
                && Arc::ptr_eq(&entry.source.bytes, &prev.bytes)
        });
        let prev = prev.clone();
        let next = image.clone();
        let mut compare = tokio::task::JoinSet::new();
        compare.spawn_blocking(move || {
            let pixels = decode(next.mime_type, &next.bytes, size)?;
            let previous = cached
                .map(|c| c.pixels)
                .or_else(|| decode(&prev.mime_type, &prev.bytes, size));
            let same = previous.is_some_and(|last| same_pixels(&last, &pixels));
            Some((
                same,
                Sample {
                    source: next,
                    pixels,
                },
            ))
        });
        // Dropping the set cancels queued decodes. A running decoder only
        // owns image data and cannot delay emergency_stop or publish a result.
        let (urgent, hub) = steer.split_mut();
        let wait = async {
            tokio::select! {
                biased;
                _ = wait_urgent_steer(urgent, hub) => Err(PixelInterrupt::UrgentSteer),
                result = compare.join_next() => Ok(result),
            }
        };
        let result = self
            .while_connected(wait, "screen comparison")
            .await
            .ok_or(PixelInterrupt::Terminated)??;
        let Some(Ok(Some((same, entry)))) = result else {
            // An unavailable comparison cannot establish a repeated screen.
            return Ok(false);
        };
        self.pixel_cache = Some(entry);
        Ok(same)
    }
}

// Both decoders have already checked the frame dimensions. Most screenshots
// are opaque RGB, so compare rows directly without expanding or hashing them.
fn same_pixels(a: &DynamicImage, b: &DynamicImage) -> bool {
    if a.color() == b.color() {
        if a.as_bytes() == b.as_bytes() {
            return true;
        }
        if !a.color().has_alpha() {
            return false;
        }
    }
    // Normalize gray, palette and RGB while preserving 16-bit changes.
    a.to_rgba16()
        .pixels()
        .zip(b.to_rgba16().pixels())
        .all(|(x, y)| x == y || (x[3] == 0 && y[3] == 0))
}

pub(crate) fn decode(mime: &str, bytes: &[u8], size: (u32, u32)) -> Option<DynamicImage> {
    let (width, height) = size;
    if bytes.len() > 8 * 1024 * 1024
        || width == 0
        || height == 0
        || width > 4096
        || height > 4096
        || width * height > 4 * 1024 * 1024
    {
        return None;
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(width);
    limits.max_image_height = Some(height);
    limits.max_alloc = Some(32 * 1024 * 1024);
    let input = Cursor::new(bytes);
    let mut decoder: Box<dyn ImageDecoder + '_> = match mime {
        "image/png" => {
            let png = PngDecoder::with_limits(input, limits.clone()).ok()?;
            if png.is_apng().ok()? {
                return None;
            }
            Box::new(png)
        }
        "image/jpeg" => Box::new(JpegDecoder::new(input).ok()?),
        "image/webp" => {
            let webp = WebPDecoder::new(input).ok()?;
            if webp.has_animation() {
                return None;
            }
            Box::new(webp)
        }
        _ => return None,
    };
    if decoder.dimensions() != size {
        return None;
    }
    decoder.set_limits(limits).ok()?;
    DynamicImage::from_decoder(decoder).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, ImageFormat, Rgba};

    fn encode(image: &DynamicImage, format: ImageFormat) -> Vec<u8> {
        let mut data = Cursor::new(Vec::new());
        image.write_to(&mut data, format).unwrap();
        data.into_inner()
    }

    #[test]
    fn lossless_encodings_and_jpeg_decode_to_the_same_black_screen() {
        let gray = DynamicImage::new_luma8(3, 2);
        let rgb = DynamicImage::new_rgb8(3, 2);
        for (image, format, mime) in [
            (&gray, ImageFormat::Png, "image/png"),
            (&rgb, ImageFormat::WebP, "image/webp"),
            (&rgb, ImageFormat::Jpeg, "image/jpeg"),
        ] {
            let decoded = decode(mime, &encode(image, format), (3, 2)).unwrap();
            assert!(same_pixels(&gray, &decoded));
        }
    }

    #[test]
    fn ignore_only_invisible_rgb_and_preserve_low_bits() {
        let sample = |red, alpha| {
            DynamicImage::ImageRgba16(ImageBuffer::from_pixel(1, 1, Rgba([red, 0, 0, alpha])))
        };
        assert!(same_pixels(&sample(1, 0), &sample(2, 0)));
        assert!(!same_pixels(&sample(1, 1), &sample(2, 1)));
        assert!(!same_pixels(&sample(1, 1), &sample(1, 0)));
    }

    #[test]
    fn invalid_mismatched_or_oversized_images_cannot_confirm_repetition() {
        let mut data = encode(&DynamicImage::new_luma8(2, 1), ImageFormat::Png);
        assert!(decode("image/png", &data[..12], (2, 1)).is_none());
        assert!(decode("image/jpeg", &data, (2, 1)).is_none());
        assert!(decode("image/png", &data, (3, 1)).is_none());
        assert!(decode("image/png", &data, (u32::MAX, 2)).is_none());
        data.resize(8 * 1024 * 1024 + 1, 0);
        assert!(decode("image/png", &data, (2, 1)).is_none());
    }
}
