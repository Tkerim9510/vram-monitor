//! Procedurally rendered monochrome app icon.
//!
//! Pixels are computed once at startup for the window icon and at build time for
//! the executable's icon resource. No image files or extra crates are involved.

/// Renders a `size` × `size` straight-alpha RGBA icon, row-major from top to bottom.
///
/// The design is a dark rounded tile with a thin gray rim and a white bar-gauge
/// inside a rounded frame (three ascending bars on a shared baseline). Small
/// sizes use a simplified, bolder bar-gauge so it stays readable at 16–24 px.
pub fn rgba(size: u32) -> Vec<u8> {
    let side = size as usize;
    let mut pixels = vec![0u8; side * side * 4];
    if side == 0 {
        return pixels;
    }

    let pixel = 1.0 / size as f32;
    let detailed = size >= 28;
    for y in 0..side {
        for x in 0..side {
            let color = sample(x as f32 + 0.5, y as f32 + 0.5, pixel, detailed);
            let offset = (y * side + x) * 4;
            pixels[offset..offset + 4].copy_from_slice(&color);
        }
    }
    pixels
}

/// Premultiplied grayscale layer used while compositing one pixel.
#[derive(Clone, Copy, Default)]
struct Layer {
    value: f32,
    alpha: f32,
}

impl Layer {
    fn over(&mut self, luma: f32, alpha: f32) {
        let alpha = alpha.clamp(0.0, 1.0);
        if alpha <= 0.0 {
            return;
        }
        self.value = luma * alpha + self.value * (1.0 - alpha);
        self.alpha = alpha + self.alpha * (1.0 - alpha);
    }

    fn finish(self) -> [u8; 4] {
        if self.alpha <= 0.0 {
            return [0, 0, 0, 0];
        }
        let luma = (self.value / self.alpha).clamp(0.0, 1.0);
        let v = (luma * 255.0).round() as u8;
        let a = (self.alpha * 255.0).round() as u8;
        [v, v, v, a]
    }
}

fn sample(x: f32, y: f32, pixel: f32, detailed: bool) -> [u8; 4] {
    let px = x * pixel;
    let py = y * pixel;

    // Rounded tile: black-to-charcoal vertical gradient with a gray rim.
    let tile = rounded_box(px, py, 0.5, 0.5, 0.46, 0.46, 0.22);
    let tile_alpha = coverage(tile, pixel);
    if tile_alpha <= 0.0 {
        return [0, 0, 0, 0];
    }

    let t = ((py - 0.04) / 0.92).clamp(0.0, 1.0);
    let mut layer = Layer::default();
    layer.over(lerp(0.13, 0.035, t), tile_alpha);

    let rim_alpha = (tile_alpha - coverage(tile + 0.018, pixel)).max(0.0);
    layer.over(lerp(0.36, 0.21, t), rim_alpha);

    let mark_alpha = if detailed {
        mark_detailed(px, py, pixel)
    } else {
        mark_compact(px, py, pixel)
    };
    layer.over(0.975, mark_alpha);

    layer.finish()
}

/// Full mark: rounded frame with three ascending bars inside.
fn mark_detailed(px: f32, py: f32, pixel: f32) -> f32 {
    let frame = rounded_box(px, py, 0.5, 0.5, 0.305, 0.305, 0.105);
    let mut alpha = (coverage(frame, pixel) - coverage(frame + 0.062, pixel)).max(0.0);

    let bar_width = 0.070;
    let gap = 0.046;
    let total_width = 3.0 * bar_width + 2.0 * gap;
    let left = 0.5 - total_width * 0.5;
    let baseline = 0.705;
    for (index, height) in [0.165, 0.270, 0.365].into_iter().enumerate() {
        let cx = left + bar_width * 0.5 + index as f32 * (bar_width + gap);
        let cy = baseline - height * 0.5;
        let bar = rounded_box(
            px,
            py,
            cx,
            cy,
            bar_width * 0.5,
            height * 0.5,
            bar_width * 0.5,
        );
        alpha = alpha.max(coverage(bar, pixel));
    }
    alpha
}

/// Compact mark for 16–24 px: three bolder bars without the frame.
fn mark_compact(px: f32, py: f32, pixel: f32) -> f32 {
    let bar_width = 0.125;
    let gap = 0.070;
    let total_width = 3.0 * bar_width + 2.0 * gap;
    let left = 0.5 - total_width * 0.5;
    let baseline = 0.760;
    let mut alpha = 0.0f32;
    for (index, height) in [0.220, 0.360, 0.500].into_iter().enumerate() {
        let cx = left + bar_width * 0.5 + index as f32 * (bar_width + gap);
        let cy = baseline - height * 0.5;
        let bar = rounded_box(
            px,
            py,
            cx,
            cy,
            bar_width * 0.5,
            height * 0.5,
            bar_width * 0.5,
        );
        alpha = alpha.max(coverage(bar, pixel));
    }
    alpha
}

/// Signed distance to a rounded box (negative inside).
fn rounded_box(px: f32, py: f32, cx: f32, cy: f32, half_w: f32, half_h: f32, radius: f32) -> f32 {
    let qx = (px - cx).abs() - (half_w - radius);
    let qy = (py - cy).abs() - (half_h - radius);
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let inside = qx.max(qy).min(0.0);
    outside + inside - radius
}

/// Anti-aliased coverage for a signed distance, with a one-pixel transition.
fn coverage(distance: f32, pixel: f32) -> f32 {
    (0.5 - distance / pixel).clamp(0.0, 1.0)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_transparent_corners_and_opaque_grayscale_center() {
        for size in [16, 24, 32, 128] {
            let pixels = rgba(size);
            assert_eq!(pixels.len(), (size * size * 4) as usize);
            let side = size as usize;

            for chunk in pixels.chunks_exact(4) {
                assert_eq!(chunk[0], chunk[1]);
                assert_eq!(chunk[1], chunk[2]);
            }

            let corner = (0 * side + 0) * 4;
            assert_eq!(pixels[corner + 3], 0);

            let center = ((side / 2) * side + side / 2) * 4;
            assert_eq!(pixels[center + 3], 255);
            assert!(
                pixels[center] > 200,
                "center pixel should be part of the white mark"
            );
        }
    }

    #[test]
    fn marks_are_drawn_in_both_detail_levels() {
        for size in [16, 24, 32, 64] {
            let pixels = rgba(size);
            let bright = pixels
                .chunks_exact(4)
                .filter(|p| p[3] == 255 && p[0] > 200)
                .count();
            let dark = pixels
                .chunks_exact(4)
                .filter(|p| p[3] == 255 && p[0] < 90)
                .count();
            assert!(bright > 10, "size {size} should contain white mark pixels");
            assert!(dark > 10, "size {size} should contain dark tile pixels");
        }
    }
}
