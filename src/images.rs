//! A size cap for images that would not fit in a GPU texture.
//!
//! egui uploads an image as one texture, and a backend accepts only textures up
//! to `max_texture_side` pixels per side (8192 on the GPU this was measured on).
//! `egui_extras`' `ImageCrateLoader` decodes a picture at its full size and
//! ignores the display `SizeHint`, while egui's `load_texture` only a
//! `debug_assert`s the limit — so a 9958x3174 PNG on a live feed (the
//! `electionlawblog.org` logo that crashed the window) panicked the whole app
//! in a debug build, and would hand an invalid texture to the GPU in release.
//!
//! This loader closes that gap without replacing the normal loaders. It is
//! offered the bytes first, reads only the dimensions from the header, and:
//!
//! * declines when the picture already fits, so `egui_extras` keeps decoding it
//!   as before — including its animated GIF and WebP loaders;
//! * decodes and shrinks off the UI thread when a side is too long, keeping
//!   the original size in `ColorImage::source_size` so the picture is still
//!   drawn at its true proportions and the viewer still reports its real size.
//!
//! AVIF is left to [`crate::avif`], which shrinks its own output; both use
//! [`shrink_to_texture_side`]. SVG is left to `egui_extras`' vector loader.

use std::collections::HashMap;
use std::sync::Arc;

use egui::load::{Bytes, BytesPoll, ImageLoadResult, ImageLoader, ImagePoll, LoadError, SizeHint};
use egui::mutex::Mutex;
use egui::{ColorImage, Context};

/// The loader's id, namespaced so it cannot collide with egui's own.
pub const LOADER_ID: &str = "limonada::images::BoundedImageLoader";

/// Install the bounded loader, once.
///
/// Add it after `egui_extras::install_image_loaders` and before
/// [`crate::avif::install`]: egui asks the most recently added loader first.
pub fn install(ctx: &Context) {
    if !ctx.is_loader_installed(LOADER_ID) {
        ctx.add_image_loader(Arc::new(BoundedImageLoader::default()));
    }
}

/// Scale a decoded picture down so neither side exceeds `max_side`.
///
/// Returns the picture unchanged when it already fits. Otherwise each
/// destination pixel is the box average of the source rectangle it covers,
/// which keeps the proportions and avoids the dropped rows a nearest-neighbour
/// shrink would leave on a large reduction. `source_size` keeps the original
/// dimensions, so the UI still knows how big the picture really is even though
/// the texture is smaller.
///
/// Pixels are averaged as egui stores them (premultiplied RGBA), so a
/// transparent pixel contributes nothing to its neighbours' colour.
pub fn shrink_to_texture_side(image: ColorImage, max_side: usize) -> ColorImage {
    let max_side = max_side.max(1);
    let [width, height] = image.size;
    if width <= max_side && height <= max_side {
        return image;
    }

    // Scale so the longer side lands on the limit, keeping the aspect ratio.
    let scale = width.max(height) as f64 / max_side as f64;
    let new_w = ((width as f64 / scale).round() as usize).clamp(1, max_side);
    let new_h = ((height as f64 / scale).round() as usize).clamp(1, max_side);

    let mut pixels = Vec::with_capacity(new_w * new_h);
    for y in 0..new_h {
        let y0 = y * height / new_h;
        let y1 = ((y + 1) * height / new_h).max(y0 + 1).min(height);
        for x in 0..new_w {
            let x0 = x * width / new_w;
            let x1 = ((x + 1) * width / new_w).max(x0 + 1).min(width);
            let mut sum = [0u32; 4];
            let mut count = 0u32;
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let pixel = image.pixels[sy * width + sx].to_array();
                    for (acc, channel) in sum.iter_mut().zip(pixel) {
                        *acc += channel as u32;
                    }
                    count += 1;
                }
            }
            let count = count.max(1);
            pixels.push(egui::Color32::from_rgba_premultiplied(
                (sum[0] / count) as u8,
                (sum[1] / count) as u8,
                (sum[2] / count) as u8,
                (sum[3] / count) as u8,
            ));
        }
    }

    let mut shrunk = ColorImage::new([new_w, new_h], pixels);
    shrunk.source_size = egui::vec2(width as f32, height as f32);
    shrunk
}

/// What is known about one oversized URI.
enum Entry {
    /// Decoding and shrinking on a worker thread.
    Decoding {
        size: Option<egui::Vec2>,
    },
    Ready(Result<Arc<ColorImage>, String>),
}

#[derive(Default)]
struct BoundedImageLoader {
    cache: Arc<Mutex<HashMap<String, Entry>>>,
}

impl ImageLoader for BoundedImageLoader {
    fn id(&self) -> &str {
        LOADER_ID
    }

    fn load(&self, ctx: &Context, uri: &str, _size_hint: SizeHint) -> ImageLoadResult {
        if let Some(entry) = self.cache.lock().get(uri) {
            return match entry {
                Entry::Decoding { size } => Ok(ImagePoll::Pending { size: *size }),
                Entry::Ready(Ok(image)) => Ok(ImagePoll::Ready {
                    image: Arc::clone(image),
                }),
                Entry::Ready(Err(message)) => Err(LoadError::Loading(message.clone())),
            };
        }

        // The bytes come from egui's own byte loaders — the HTTP one from
        // egui_extras, `file://` from its file loader, or included bytes.
        let bytes = match ctx.try_load_bytes(uri) {
            Ok(BytesPoll::Ready { bytes, .. }) => bytes,
            // Still downloading: wait here so a picture that turns out to be too
            // large is never handed to the full-size loader in the meantime.
            Ok(BytesPoll::Pending { .. }) => return Ok(ImagePoll::Pending { size: None }),
            Err(LoadError::NotSupported | LoadError::NoMatchingBytesLoader) => {
                return Err(LoadError::NotSupported);
            }
            Err(err) => return Err(err),
        };

        // Only formats the `image` crate reads itself. AVIF is not enabled in
        // that crate (see `Cargo.toml`) and is handled by `crate::avif`; SVG is
        // not recognised by `image` and is handled by egui_extras' vector loader.
        let Some(format) = image::guess_format(&bytes)
            .ok()
            .filter(|format| format.reading_enabled())
        else {
            return Err(LoadError::NotSupported);
        };

        // Reading only the header is cheap; a picture that fits is left to the
        // normal loader so its animation and cache behave exactly as before.
        let Ok((width, height)) =
            image::ImageReader::with_format(std::io::Cursor::new(&bytes[..]), format)
                .into_dimensions()
        else {
            return Err(LoadError::NotSupported);
        };
        let max_side = ctx.input(|input| input.max_texture_side).max(1);
        let (width, height) = (width as usize, height as usize);
        if width <= max_side && height <= max_side {
            return Err(LoadError::NotSupported);
        }

        let size = Some(egui::vec2(width as f32, height as f32));
        self.cache
            .lock()
            .insert(uri.to_owned(), Entry::Decoding { size });
        spawn_decode(
            Arc::clone(&self.cache),
            ctx.clone(),
            uri.to_owned(),
            bytes,
            max_side,
        );
        Ok(ImagePoll::Pending { size })
    }

    fn forget(&self, uri: &str) {
        self.cache.lock().remove(uri);
    }

    fn forget_all(&self) {
        self.cache.lock().clear();
    }

    /// Memory held by shrunk pictures, which egui reports as this loader's use.
    /// A still-decoding entry holds nothing yet, since the bytes belong to the
    /// byte loader.
    fn byte_size(&self) -> usize {
        self.cache
            .lock()
            .values()
            .map(|entry| match entry {
                Entry::Decoding { .. } | Entry::Ready(Err(_)) => 0,
                Entry::Ready(Ok(image)) => {
                    image.pixels.len() * std::mem::size_of::<egui::Color32>()
                }
            })
            .sum()
    }

    fn has_pending(&self) -> bool {
        self.cache
            .lock()
            .values()
            .any(|entry| matches!(entry, Entry::Decoding { .. }))
    }
}

/// Decode a raster picture and shrink it to fit the GPU's texture limit.
fn decode_bounded(bytes: &[u8], max_side: usize) -> Result<ColorImage, String> {
    let decoded = image::load_from_memory(bytes).map_err(|err| err.to_string())?;
    let size = [decoded.width() as usize, decoded.height() as usize];
    let rgba = decoded.into_rgba8();
    let image = ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
    Ok(shrink_to_texture_side(image, max_side))
}

/// Decode and shrink off the UI thread, like the AVIF loader does.
fn spawn_decode(
    cache: Arc<Mutex<HashMap<String, Entry>>>,
    ctx: Context,
    uri: String,
    bytes: Bytes,
    max_side: usize,
) {
    let (thread_cache, thread_uri) = (Arc::clone(&cache), uri.clone());
    let spawned = std::thread::Builder::new()
        .name("limonada-image-fit".to_owned())
        .spawn(move || {
            let decoded = decode_bounded(&bytes, max_side).map(Arc::new);
            let mut cache = thread_cache.lock();
            // `forget_image` may have dropped the entry while this ran; do not
            // resurrect it in that case.
            if let Some(entry) = cache.get_mut(&thread_uri) {
                *entry = Entry::Ready(decoded);
            }
            drop(cache);
            ctx.request_repaint();
        });

    if let Err(err) = spawned
        && let Some(entry) = cache.lock().get_mut(&uri)
    {
        *entry = Entry::Ready(Err(format!("could not start a decode thread: {err}")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real 2x2 PNG, the same bytes `tests/image_formats.rs` uses.
    const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAGElEQVR4nAXBAQEAAAjDIG7/zhNE0k3CAz7tBf5/xlWuAAAAAElFTkSuQmCC";

    fn decode_base64(input: &str) -> Vec<u8> {
        fn sextet(byte: u8) -> Option<u32> {
            match byte {
                b'A'..=b'Z' => Some(u32::from(byte - b'A')),
                b'a'..=b'z' => Some(u32::from(byte - b'a') + 26),
                b'0'..=b'9' => Some(u32::from(byte - b'0') + 52),
                b'+' => Some(62),
                b'/' => Some(63),
                _ => None,
            }
        }
        let mut out = Vec::new();
        let mut buffer = 0u32;
        let mut bits = 0u32;
        for byte in input.bytes() {
            let Some(value) = sextet(byte) else {
                continue;
            };
            buffer = (buffer << 6) | value;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((buffer >> bits) as u8);
            }
        }
        out
    }

    #[test]
    fn a_picture_that_already_fits_is_left_alone() {
        let image = ColorImage::filled([8, 4], egui::Color32::RED);
        let same = shrink_to_texture_side(image.clone(), 8);
        assert_eq!(same.size, [8, 4]);
        assert_eq!(same.pixels, image.pixels);
    }

    #[test]
    fn an_oversized_picture_is_shrunk_to_the_limit_keeping_its_proportions() {
        let image = ColorImage::filled(
            [100, 20],
            egui::Color32::from_rgba_premultiplied(10, 20, 30, 255),
        );
        let shrunk = shrink_to_texture_side(image, 10);
        assert_eq!(
            shrunk.size,
            [10, 2],
            "100x20 fits into a 10-pixel side as 10x2"
        );
        assert!(
            shrunk.size[0] <= 10 && shrunk.size[1] <= 10,
            "no side may exceed the limit, got {:?}",
            shrunk.size
        );
        assert_eq!(
            shrunk.source_size,
            egui::vec2(100.0, 20.0),
            "the original size is kept so the UI still draws it at its true proportions"
        );
        // Averaging plain pixels keeps the colour.
        assert_eq!(
            shrunk.pixels[0],
            egui::Color32::from_rgba_premultiplied(10, 20, 30, 255)
        );
    }

    #[test]
    fn a_very_wide_picture_never_shrinks_a_side_to_zero() {
        let image = ColorImage::filled([1000, 3], egui::Color32::WHITE);
        let shrunk = shrink_to_texture_side(image, 10);
        assert_eq!(shrunk.size, [10, 1]);
    }

    /// A plain 1100x4 PNG, bigger than the 1024 texture limit the test uses.
    /// Generated here because a 1100-pixel-wide picture is the point.
    fn wide_png() -> Vec<u8> {
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            1100,
            4,
            image::Rgba([10, 20, 30, 255]),
        ))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .expect("the test PNG should encode");
        png
    }

    /// The shipped crash: a picture wider than the GPU's texture limit. egui's
    /// `load_texture` `debug_assert`s that limit and egui_extras decodes at full
    /// size, so without this loader the assertion panics — exactly what closed
    /// the window on the 9958x3174 logo. 1024 is the smallest limit egui's font
    /// atlas allows, so that is the limit here.
    #[test]
    fn an_image_over_the_texture_limit_loads_shrunk_instead_of_panicking() {
        let ctx = Context::default();
        egui_extras::install_image_loaders(&ctx);
        install(&ctx);
        let uri = "bytes://limonada-wide.png";
        ctx.include_bytes(uri, wide_png());

        let texture = poll_texture(&ctx, uri, 1024).expect("the 1100x4 PNG should load at all");
        assert_eq!(
            texture,
            egui::vec2(1100.0, 4.0),
            "the picture still reports its original size"
        );
    }

    /// A picture that fits is declined, so egui_extras remains the loader for
    /// normal images (and their animation).
    #[test]
    fn a_picture_within_the_limit_still_loads_through_egui_extras() {
        let ctx = Context::default();
        egui_extras::install_image_loaders(&ctx);
        install(&ctx);
        let uri = "bytes://limonada-small.png";
        ctx.include_bytes(uri, decode_base64(PNG_BASE64));

        let texture = poll_texture(&ctx, uri, 1024).expect("the 2x2 PNG should load");
        assert_eq!(texture, egui::vec2(2.0, 2.0));
    }

    /// Drive frames with the given texture limit until the loader reports a
    /// texture, as the UI does while a picture is on its way.
    fn poll_texture(ctx: &Context, uri: &str, max_texture_side: usize) -> Option<egui::Vec2> {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(400.0, 300.0),
            )),
            max_texture_side: Some(max_texture_side),
            ..Default::default()
        };

        for _ in 0..200 {
            let mut output = ctx.run_ui(input.clone(), |ui| {
                ui.add(egui::Image::new(uri));
            });
            output.textures_delta.clear();

            if let Ok(egui::load::TexturePoll::Ready { texture }) =
                ctx.try_load_texture(uri, egui::TextureOptions::LINEAR, SizeHint::default())
            {
                return Some(texture.size);
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        None
    }
}
