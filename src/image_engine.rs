use image::{DynamicImage, GenericImageView, Pixel};
use std::path::Path;
use webp::{Encoder, WebPConfig};

pub struct ImageEngine {
    pub trim_pages: bool,
    pub smart_trim_pages: bool,
    pub trim_min_size: f64,
    pub smart_trim_threshold: f64,
    pub smart_trim_tolerance: f64,
    pub resize_percentage: Option<f32>,
    pub quality: f32,
    pub fast: bool,
}

impl ImageEngine {
    pub fn process_image(&self, source_path: &Path, dest_path: &Path) -> Result<(), String> {
        let img = image::open(source_path).map_err(|e| e.to_string())?;
        let img = self.prepare(img)?;
        let encoder = Encoder::from_image(&img).map_err(str::to_owned)?;
        let mut config = WebPConfig::new().map_err(|_| "Cannot initialize WebP")?;
        config.quality = self.quality;
        if self.fast {
            config.method = 2;
        }
        let bytes = encoder
            .encode_advanced(&config)
            .map_err(|e| format!("WebP: {e:?}"))?;
        std::fs::write(dest_path, &*bytes)
            .map_err(|e| format!("Writing {}: {e}", dest_path.display()))
    }

    // Work on views of the decoded pixels. A second trim doesn't require another
    // full-page allocation, and both passes respect the original minimum size.
    fn crop_bounds<I: GenericImageView>(&self, img: &I) -> Rect
    where
        I::Pixel: Pixel<Subpixel = u8>,
    {
        let (w, h) = img.dimensions();
        let mut area = Rect(0, 0, w, h);
        for (enabled, threshold, tolerance) in [
            (self.trim_pages, 1.0, 5.0),
            (
                self.smart_trim_pages,
                self.smart_trim_threshold,
                self.smart_trim_tolerance,
            ),
        ] {
            if !enabled {
                continue;
            }
            let view = img.view(area.0, area.1, area.2, area.3);
            if let Some(bounds) = Self::calculate_smart_trim_bounds(&*view, threshold, tolerance)
                && bounds.width() as f64 >= w as f64 * self.trim_min_size
                && bounds.height() as f64 >= h as f64 * self.trim_min_size
            {
                area = Rect(area.0 + bounds.0, area.1 + bounds.1, bounds.2, bounds.3);
            }
        }
        area
    }

    pub(crate) fn prepare(&self, mut img: DynamicImage) -> Result<DynamicImage, String> {
        // Keep opaque images in RGB and scan grayscale pages before expanding them.
        let area = match &img {
            DynamicImage::ImageRgb8(buf) => self.crop_bounds(buf),
            DynamicImage::ImageLuma8(buf) => self.crop_bounds(buf),
            DynamicImage::ImageRgba8(buf) => self.crop_bounds(buf),
            _ => {
                let rgba = img.into_rgba8();
                let area = self.crop_bounds(&rgba);
                img = DynamicImage::ImageRgba8(rgba);
                area
            }
        };
        let scale = self.resize_percentage.unwrap_or(100.0) / 100.0;
        let width = (area.2 as f32 * scale).round().max(1.0) as u32;
        let height = (area.3 as f32 * scale).round().max(1.0) as u32;
        if width > 16383 || height > 16383 {
            return Err(format!(
                "Requested size {width}x{height} exceeds WebP's 16383 px limit"
            ));
        }
        if (area.2, area.3) != img.dimensions() {
            img = img.crop_imm(area.0, area.1, area.2, area.3);
        }
        if (width, height) != img.dimensions() {
            img = img.resize_exact(width, height, image::imageops::FilterType::Lanczos3);
        }
        if matches!(img, DynamicImage::ImageLuma8(_)) {
            img = DynamicImage::ImageRgb8(img.into_rgb8());
        }
        Ok(img)
    }

    fn calculate_smart_trim_bounds<I: GenericImageView>(
        img: &I,
        row_bg_threshold: f64,
        color_tolerance_pct: f64,
    ) -> Option<Rect>
    where
        I::Pixel: Pixel<Subpixel = u8>,
    {
        let (width, height) = img.dimensions();
        if width <= 1 || height <= 1 {
            return None;
        }
        let px = |x, y| img.get_pixel(x, y).to_rgb().0;

        // Average 4 corners
        let corners = [
            (0, 0),
            (width - 1, 0),
            (0, height - 1),
            (width - 1, height - 1),
        ];
        let mut bg_r = 0.0;
        let mut bg_g = 0.0;
        let mut bg_b = 0.0;
        let mut corner_count = 0;

        for &(cx, cy) in &corners {
            let rgba = px(cx, cy);
            bg_r += rgba[0] as f64;
            bg_g += rgba[1] as f64;
            bg_b += rgba[2] as f64;
            corner_count += 1;
        }

        if corner_count == 0 {
            return None;
        }

        bg_r /= corner_count as f64;
        bg_g /= corner_count as f64;
        bg_b /= corner_count as f64;

        // PERFORMANCE: integer math for the per-pixel check (|a-b| via saturating
        // abs_diff) instead of three f64 conversions + float ops per pixel.
        let tolerance_i = (255.0 * (color_tolerance_pct / 100.0)).round() as i32;
        let (bg_r, bg_g, bg_b) = (bg_r as u8, bg_g as u8, bg_b as u8);

        let is_background = |x: u32, y: u32| -> bool {
            let p = px(x, y);
            let diff = (p[0].abs_diff(bg_r) as i32
                + p[1].abs_diff(bg_g) as i32
                + p[2].abs_diff(bg_b) as i32)
                / 3;
            diff <= tolerance_i
        };

        // PERFORMANCE: stops scanning a line as soon as the threshold can no longer be met.
        fn line_is_background(total: u32, threshold: f64, is_bg_at: impl Fn(u32) -> bool) -> bool {
            if total == 0 {
                return true;
            }
            let mut count = 0u32;
            let mut misses = 0u32;
            for i in 0..total {
                if is_bg_at(i) {
                    count += 1;
                } else {
                    misses += 1;
                    if ((total - misses) as f64) / (total as f64) < threshold {
                        return false;
                    }
                }
            }
            (count as f64) / (total as f64) >= threshold
        }

        let row_is_bg = |y: u32, x_from: u32, x_to: u32| -> bool {
            line_is_background(x_to.saturating_sub(x_from) + 1, row_bg_threshold, |i| {
                is_background(x_from + i, y)
            })
        };

        let col_is_bg = |x: u32, y_from: u32, y_to: u32| -> bool {
            line_is_background(y_to.saturating_sub(y_from) + 1, row_bg_threshold, |i| {
                is_background(x, y_from + i)
            })
        };

        let mut top = 0;
        for y in 0..(height / 2) {
            if row_is_bg(y, 0, width - 1) {
                top = y + 1;
            } else {
                break;
            }
        }

        let mut bottom = height - 1;
        for y in (top..=(height - 1)).rev() {
            if row_is_bg(y, 0, width - 1) {
                bottom = y.saturating_sub(1);
            } else {
                break;
            }
        }

        let mut left = 0;
        for x in 0..(width / 2) {
            if col_is_bg(x, top, bottom) {
                left = x + 1;
            } else {
                break;
            }
        }

        let mut right = width - 1;
        for x in (left..=(width - 1)).rev() {
            if col_is_bg(x, top, bottom) {
                right = x.saturating_sub(1);
            } else {
                break;
            }
        }

        if left >= right || top >= bottom {
            return None;
        }

        if left == 0 && top == 0 && right == width - 1 && bottom == height - 1 {
            return None;
        }

        Some(Rect(left, top, right - left + 1, bottom - top + 1))
    }
}

pub struct Rect(pub u32, pub u32, pub u32, pub u32);

impl Rect {
    pub fn width(&self) -> u32 {
        self.2
    }
    pub fn height(&self) -> u32 {
        self.3
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    fn engine() -> ImageEngine {
        ImageEngine {
            trim_pages: true,
            smart_trim_pages: true,
            trim_min_size: 0.75,
            smart_trim_threshold: 0.97,
            smart_trim_tolerance: 8.,
            resize_percentage: None,
            quality: 67.,
            fast: false,
        }
    }

    #[test]
    fn two_trims_respect_the_original_minimum() {
        let mut img = solid(100, 100, [255; 4]);
        for y in 18..82 {
            for x in 18..82 {
                img.put_pixel(x, y, Rgba([0, 0, 0, 255]));
            }
        }
        // Force strict trim to leave an 80px square, then let smart trim
        // detect 64px of remaining content (below the original 75% limit).
        img.put_pixel(10, 50, Rgba([0, 0, 0, 255]));
        img.put_pixel(89, 50, Rgba([0, 0, 0, 255]));
        img.put_pixel(50, 89, Rgba([0, 0, 0, 255]));
        img.put_pixel(50, 10, Rgba([0, 0, 0, 255]));
        assert_eq!(engine().prepare(img.into()).unwrap().dimensions(), (80, 80));
    }

    #[test]
    fn oversized_resize_returns_error_before_allocating() {
        let mut e = engine();
        e.resize_percentage = Some(100000.0);
        assert!(e.prepare(solid(40, 40, [255; 4]).into()).is_err());
    }

    fn solid(w: u32, h: u32, c: [u8; 4]) -> RgbaImage {
        RgbaImage::from_pixel(w, h, Rgba(c))
    }

    #[test]
    fn trims_uniform_border() {
        let mut img = solid(100, 100, [255, 255, 255, 255]);
        for y in 10..=89 {
            for x in 20..=79 {
                img.put_pixel(x, y, Rgba([0, 0, 0, 255]));
            }
        }
        let r = ImageEngine::calculate_smart_trim_bounds(&img, 1.0, 5.0).unwrap();
        assert_eq!((r.0, r.1, r.width(), r.height()), (20, 10, 60, 80));
    }

    #[test]
    fn smart_trim_ignores_small_marks() {
        let mut img = solid(100, 100, [255, 255, 255, 255]);
        for y in 10..=89 {
            for x in 20..=79 {
                img.put_pixel(x, y, Rgba([0, 0, 0, 255]));
            }
        }
        // A 2px "page number" in the bottom margin (2% of the row).
        img.put_pixel(50, 95, Rgba([0, 0, 0, 255]));
        img.put_pixel(51, 95, Rgba([0, 0, 0, 255]));
        let r = ImageEngine::calculate_smart_trim_bounds(&img, 0.97, 8.0).unwrap();
        assert_eq!((r.0, r.1, r.width(), r.height()), (20, 10, 60, 80));
        let strict = ImageEngine::calculate_smart_trim_bounds(&img, 1.0, 8.0).unwrap();
        assert_eq!(strict.1 + strict.height() - 1, 95);
    }

    #[test]
    fn fully_background_returns_none() {
        let img = solid(50, 50, [255, 255, 255, 255]);
        assert!(ImageEngine::calculate_smart_trim_bounds(&img, 1.0, 5.0).is_none());
    }

    #[test]
    fn tiny_image_returns_none() {
        assert!(
            ImageEngine::calculate_smart_trim_bounds(&solid(1, 1, [0, 0, 0, 255]), 1.0, 5.0)
                .is_none()
        );
        assert!(
            ImageEngine::calculate_smart_trim_bounds(&solid(2, 1, [0, 0, 0, 255]), 1.0, 5.0)
                .is_none()
        );
        assert!(
            ImageEngine::calculate_smart_trim_bounds(&solid(1, 2, [0, 0, 0, 255]), 1.0, 5.0)
                .is_none()
        );
    }
}
