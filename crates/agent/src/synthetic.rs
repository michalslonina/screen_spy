use image::{Rgba, RgbaImage};

/// A deterministic moving desktop used for tests, self-tests, and machines
/// where screen capture permission is unavailable. Mostly static, like a real
/// desktop, with a moving bar so frames actually differ.
pub fn render(width: u32, height: u32, t_ms: u64) -> RgbaImage {
    let width = width.max(64);
    let height = height.max(36);
    let mut img = RgbaImage::from_pixel(width, height, Rgba([18, 22, 28, 255]));

    // Faint grid.
    for x in (0..width).step_by(64) {
        for y in 0..height {
            img.put_pixel(x, y, Rgba([28, 33, 42, 255]));
        }
    }
    for y in (0..height).step_by(64) {
        for x in 0..width {
            img.put_pixel(x, y, Rgba([28, 33, 42, 255]));
        }
    }

    // A "window" with a title bar.
    let wx = width / 8;
    let wy = height / 5;
    let ww = width * 3 / 4;
    let wh = height * 3 / 5;
    for y in wy..(wy + wh).min(height) {
        for x in wx..(wx + ww).min(width) {
            img.put_pixel(x, y, Rgba([32, 38, 48, 255]));
        }
    }
    for y in wy..(wy + 28).min(height) {
        for x in wx..(wx + ww).min(width) {
            img.put_pixel(x, y, Rgba([44, 52, 66, 255]));
        }
    }

    // Moving bar: the only thing that changes, so VP9 can skip everything else.
    let span = ww.saturating_sub(120).max(1);
    let phase = t_ms / 25;
    let bx = wx + ((phase * 3) % span as u64) as u32;
    let by = wy + wh / 2 - 20;
    let color = [
        90u8.wrapping_add((phase % 128) as u8),
        120,
        200u8.wrapping_sub((phase % 100) as u8),
        255,
    ];
    for y in by..(by + 40).min(height) {
        for x in bx..(bx + 120).min(width) {
            img.put_pixel(x, y, Rgba(color));
        }
    }

    // A blocky "counter" so consecutive synthetic frames are never identical
    // even if the bar happens to be at the same place.
    let mut counter = phase;
    for bit in 0..20 {
        let cx = wx + 8 + bit * 12;
        let cy = wy + 8;
        let on = counter & 1 == 1;
        counter >>= 1;
        let px = if on {
            [230, 210, 90, 255]
        } else {
            [70, 70, 70, 255]
        };
        for y in cy..(cy + 8).min(height) {
            for x in cx..(cx + 8).min(width) {
                img.put_pixel(x, y, Rgba(px));
            }
        }
    }

    img
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod tests {
    use super::*;

    #[cfg_attr(test, test)]
    fn frames_change_over_time() {
        let a = render(320, 180, 0);
        let b = render(320, 180, 1_000);
        assert_eq!(a.dimensions(), (320, 180));
        assert_ne!(a.as_raw(), b.as_raw());
    }

    #[cfg_attr(test, test)]
    fn epoch_timestamps_do_not_overflow() {
        // Real capture timestamps are epoch milliseconds; the phase arithmetic
        // must not wrap in u32 (which panicked in self-tests).
        let img = render(320, 180, 1_700_000_000_000);
        assert_eq!(img.dimensions(), (320, 180));
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn cases() -> Vec<(&'static str, fn())> {
        vec![
            ("frames_change_over_time", frames_change_over_time),
            (
                "epoch_timestamps_do_not_overflow",
                epoch_timestamps_do_not_overflow,
            ),
        ]
    }
}
