//! Spatial 2D transform for the output stage (REND-11).
//!
//! Mirrors fo-dicom `SpatialTransform`: scale / rotation (90° steps) / flip_x /
//! flip_y / pan / reset. Rendering applies rotation first, then flips (fo-dicom
//! `ImageBase.ToBytes`). Applied to a [`RawImage`] via
//! [`SpatialTransform::apply_to`].

use super::math::Point2;
use super::RawImage;

/// A spatial 2D transform (fo-dicom `SpatialTransform`).
#[derive(Debug, Clone, PartialEq)]
pub struct SpatialTransform {
    /// Uniform scale factor applied last; 1.0 leaves the size unchanged.
    pub scale: f64,
    /// Accumulated rotation in degrees; only 90/180/270 are applied.
    pub rotation: i32,
    /// Mirror the image horizontally.
    pub flip_x: bool,
    /// Mirror the image vertically.
    pub flip_y: bool,
    /// Translation in pixels, applied before scaling.
    pub pan: Point2,
}

impl Default for SpatialTransform {
    fn default() -> Self {
        Self::new()
    }
}

impl SpatialTransform {
    /// The identity transform: unit scale, no rotation, no flips, no pan.
    pub fn new() -> Self {
        SpatialTransform {
            scale: 1.0,
            rotation: 0,
            flip_x: false,
            flip_y: false,
            pan: Point2::ORIGIN,
        }
    }

    /// Adds `angle` degrees to the accumulated rotation (fo-dicom `Rotate`).
    pub fn rotate(&mut self, angle: i32) {
        self.rotation += angle;
    }

    /// Resets to the identity transform (fo-dicom `Reset`).
    pub fn reset(&mut self) {
        *self = SpatialTransform::new();
    }

    /// True when any transform is set (fo-dicom `IsTransformed`). Scale differs
    /// from 1, a non-zero rotation or non-origin pan qualifies; flips alone do
    /// not (matching fo-dicom, which omits flips from the check).
    pub fn is_transformed(&self) -> bool {
        self.scale != 1.0 || self.rotation != 0 || self.pan != Point2::ORIGIN
    }

    /// True when [`apply_to`](Self::apply_to) would change the pixels.
    ///
    /// [`is_transformed`](Self::is_transformed) deliberately omits the flips to
    /// match fo-dicom's `IsTransformed`, so a renderer that gates on it alone
    /// silently drops `flip_x`/`flip_y`. This is the gate to use before
    /// applying the transform (FEAT-07).
    pub fn changes_pixels(&self) -> bool {
        self.is_transformed() || self.flip_x || self.flip_y
    }

    /// Rotation, flips, pan and scale a [`RawImage`] into a new image (fo-dicom
    /// `Rotate` then `Flip`, then pan, then scale). Rotation-by-90°, flips and
    /// integer pan reshape/translate the buffer (exposed pan areas are filled
    /// black); a non-1 `scale` is applied through [`RawImage::scaled`] so the
    /// public `scale` field is never a silent no-op (PR-06).
    pub fn apply_to(&self, image: &RawImage) -> RawImage {
        let (source_width, source_height) = (image.width(), image.height());

        // rotation first (fo-dicom order). Only right angles are meaningful:
        // fo-dicom's GetRotateFlipType matches 90/180/270 and treats anything
        // else as no rotation, so a 45° request is ignored (with a warning)
        // rather than silently rendered as 90°.
        let angle = self.rotation.rem_euclid(360);
        if !matches!(angle, 0 | 90 | 180 | 270) {
            tracing::warn!(
                rotation = angle,
                "only 90/180/270 degree rotations are applied"
            );
        }
        let (width, height) = if matches!(angle, 90 | 270) {
            (source_height, source_width)
        } else {
            (source_width, source_height)
        };

        // Follow each output pixel back through pan, flips and rotation.
        // Use a wide coordinate for the subtraction even with extreme pan.
        let (w, h) = (i64::from(width), i64::from(height));
        let dx = i64::from(self.pan.x.round() as i32);
        let dy = i64::from(self.pan.y.round() as i32);
        let source = image.as_bytes().as_chunks::<4>().0;
        let mut bytes = Vec::with_capacity(image.as_bytes().len());
        for y in 0..h {
            let shifted_y = y - dy;
            for x in 0..w {
                let shifted_x = x - dx;
                if !(0..w).contains(&shifted_x) || !(0..h).contains(&shifted_y) {
                    bytes.extend_from_slice(&[0, 0, 0, 0xFF]);
                    continue;
                }
                let x = if self.flip_x {
                    w - 1 - shifted_x
                } else {
                    shifted_x
                };
                let y = if self.flip_y {
                    h - 1 - shifted_y
                } else {
                    shifted_y
                };
                let (source_x, source_y) = match angle {
                    90 => (y, w - 1 - x),
                    180 => (w - 1 - x, h - 1 - y),
                    270 => (h - 1 - y, x),
                    _ => (x, y),
                };
                let pixel = source[source_y as usize * source_width as usize + source_x as usize];
                bytes.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 0xFF]);
            }
        }

        let out = RawImage::new(width, height, bytes);
        if self.scale.is_finite() && self.scale > 0.0 && self.scale != 1.0 {
            out.scaled(self.scale)
        } else {
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a RawImage from an RGB grid (row-major), given as packed colours.
    fn image(width: u32, height: u32, rgb: &[u32]) -> RawImage {
        let bytes = rgb
            .iter()
            .flat_map(|&pixel| {
                let [b, g, r, _] = pixel.to_le_bytes();
                [b, g, r, 0xFF]
            })
            .collect();
        RawImage::new(width, height, bytes)
    }

    fn red() -> u32 {
        0xFF0000
    }
    fn green() -> u32 {
        0x00FF00
    }
    fn blue() -> u32 {
        0x0000FF
    }

    fn pixel(image: &RawImage, x: u32, y: u32) -> u32 {
        let i = ((y * image.width() + x) * 4) as usize;
        let b = image.as_bytes();
        (b[i + 2] as u32) << 16 | (b[i + 1] as u32) << 8 | b[i] as u32
    }

    #[test]
    fn identity_leaves_the_image_unchanged() {
        let img = image(2, 2, &[red(), green(), blue(), 0xFFFFFF]);
        let out = SpatialTransform::new().apply_to(&img);
        assert_eq!((out.width(), out.height()), (2, 2));
        assert_eq!(pixel(&out, 0, 0), red());
        assert_eq!(pixel(&out, 1, 0), green());
    }

    #[test]
    fn a_ninety_degree_rotation_swaps_dimensions() {
        // 2x1 image becomes 1x2
        let img = image(2, 1, &[red(), green()]);
        let mut t = SpatialTransform::new();
        t.rotation = 90;
        let out = t.apply_to(&img);
        assert_eq!((out.width(), out.height()), (1, 2));
        // after 90° clockwise, the left pixel (red) ends up at the top
        assert_eq!(pixel(&out, 0, 0), red());
        assert_eq!(pixel(&out, 0, 1), green());
    }

    #[test]
    fn a_180_degree_rotation_reverses_without_swapping() {
        let img = image(2, 1, &[red(), green()]);
        let mut t = SpatialTransform::new();
        t.rotation = 180;
        let out = t.apply_to(&img);
        assert_eq!((out.width(), out.height()), (2, 1));
        assert_eq!(pixel(&out, 0, 0), green(), "the order is reversed");
        assert_eq!(pixel(&out, 1, 0), red());
    }

    #[test]
    fn flip_x_mirrors_columns() {
        let img = image(2, 1, &[red(), green()]);
        let mut t = SpatialTransform::new();
        t.flip_x = true;
        let out = t.apply_to(&img);
        assert_eq!(pixel(&out, 0, 0), green());
        assert_eq!(pixel(&out, 1, 0), red());
    }

    #[test]
    fn flip_y_mirrors_rows() {
        let img = image(1, 2, &[red(), green()]);
        let mut t = SpatialTransform::new();
        t.flip_y = true;
        let out = t.apply_to(&img);
        assert_eq!(pixel(&out, 0, 0), green());
        assert_eq!(pixel(&out, 0, 1), red());
    }

    #[test]
    fn rotate_accumulates_and_wraps() {
        let mut t = SpatialTransform::new();
        t.rotate(90);
        t.rotate(90);
        assert_eq!(t.rotation, 180);
        t.rotate(360);
        assert_eq!(t.rotation, 540, "the raw accumulated value is kept");
        // applying wraps 540 % 360 = 180
        let img = image(2, 1, &[red(), green()]);
        let out = t.apply_to(&img);
        assert_eq!(
            (out.width(), out.height()),
            (2, 1),
            "540° == 180°, dimensions preserved"
        );
    }

    #[test]
    fn is_transformed_and_reset() {
        let mut t = SpatialTransform::new();
        assert!(!t.is_transformed());
        t.rotation = 90;
        assert!(t.is_transformed());
        t.reset();
        assert!(!t.is_transformed());
        // a flip alone is not counted (matching fo-dicom)
        t.flip_x = true;
        assert!(!t.is_transformed());
    }

    #[test]
    fn pan_translates_right_and_fills_exposed_area_black() {
        let img = image(2, 1, &[red(), green()]);
        let mut t = SpatialTransform::new();
        t.pan = Point2 { x: 1.0, y: 0.0 };
        assert!(t.is_transformed());
        let out = t.apply_to(&img);
        assert_eq!(
            (out.width(), out.height()),
            (2, 1),
            "pan preserves dimensions"
        );
        assert_eq!(pixel(&out, 0, 0), 0, "left edge exposed → black");
        assert_eq!(pixel(&out, 1, 0), red(), "content shifted right");
    }

    #[test]
    fn scale_resizes_the_output_instead_of_being_a_no_op() {
        // PR-06: SpatialTransform::scale is public; it must affect the pixels.
        let img = image(2, 1, &[red(), green()]);
        let mut transform = SpatialTransform::new();
        transform.scale = 2.0;
        assert!(transform.changes_pixels());
        let out = transform.apply_to(&img);
        assert_eq!(
            (out.width(), out.height()),
            (4, 2),
            "scale 2 doubles both dimensions"
        );
    }

    #[test]
    fn combined_transform_rotates_before_flipping_and_panning() {
        let input = RawImage::new(
            3,
            2,
            vec![
                1, 2, 3, 7, 4, 5, 6, 8, 7, 8, 9, 9, 10, 11, 12, 10, 13, 14, 15, 11, 16, 17, 18, 12,
            ],
        );
        let transform = SpatialTransform {
            rotation: 90,
            flip_x: true,
            flip_y: true,
            pan: Point2 { x: -1.0, y: 1.0 },
            ..SpatialTransform::new()
        };
        let out = transform.apply_to(&input);
        assert_eq!((out.width(), out.height()), (2, 3));
        assert_eq!(
            out.as_bytes(),
            &[
                0, 0, 0, 255, 0, 0, 0, 255, 16, 17, 18, 255, 0, 0, 0, 255, 13, 14, 15, 255, 0, 0,
                0, 255,
            ]
        );
    }

    #[test]
    fn extreme_pan_fills_the_image_with_opaque_black() {
        let input = image(2, 1, &[red(), green()]);
        let transform = SpatialTransform {
            pan: Point2 {
                x: f64::NEG_INFINITY,
                y: 0.0,
            },
            ..SpatialTransform::new()
        };
        let out = transform.apply_to(&input);
        assert_eq!(out.as_bytes(), &[0, 0, 0, 255, 0, 0, 0, 255]);
    }

    #[test]
    fn pan_down_shifts_rows() {
        let img = image(1, 2, &[red(), green()]);
        let mut t = SpatialTransform::new();
        t.pan = Point2 { x: 0.0, y: 1.0 };
        let out = t.apply_to(&img);
        assert_eq!(pixel(&out, 0, 0), 0, "top row exposed → black");
        assert_eq!(pixel(&out, 0, 1), red(), "content shifted down");
    }
}
