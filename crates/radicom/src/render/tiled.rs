//! Whole-slide tile source (design §13 F4).
//!
//! A whole-slide image stores its frames as tiles plus a total pixel matrix.
//! `TiledImage` maps a region of that matrix to the intersecting frames, renders
//! each frame through [`DicomImage`] and composes them into one BGRA region.
//! The module is separate from `DicomImage`: it is a tile composer, not a new
//! renderer.

use crate::error::Error;
use crate::model::dataset::Dataset;
use crate::pixel::PixelDataRef;

use super::geometry::FunctionalGroupValues;
use super::info::ImageInfo;
use super::sink::{ImageLayout, ImageSink, RowFormat};
use super::{DicomImage, PixelRect, RawImage};
use crate::Tag;

/// Largest BGRA buffer the composer allocates for one region (or one band).
///
/// The region comes from `TotalPixelMatrixColumns/Rows` and the caller's
/// [`PixelRect`], so an unchecked size would let a hostile dataset or rect ask
/// for an arbitrary allocation. 1 GiB matches the reader's default expansion
/// cap ([`crate::io::reader::DEFAULT_MAX_INFLATED_BYTES`]).
const MAX_REGION_BYTES: usize = 1 << 30;

/// Largest number of tiles a whole-slide image may declare.
///
/// `NumberOfFrames` is an `IS` string in the dataset, so a hostile value would
/// otherwise drive a multi-billion-iteration parse and an unbounded tile list.
/// 1,048,576 tiles of 256x256 cover a 262 144 x 262 144-pixel matrix, far beyond
/// a real slide; the list is grown as tiles are parsed, so the cap bounds the
/// parse rather than reserving the whole ceiling.
const MAX_TILES: u32 = 1 << 20;

/// One tile placed in the total pixel matrix.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tile {
    /// Frame index in the dataset.
    pub frame: u32,
    /// Top-left position in total pixel matrix coordinates (0-based).
    pub origin: (u32, u32),
    /// Tile width in pixels.
    pub width: u32,
    /// Tile height in pixels.
    pub height: u32,
}

/// A whole-slide image whose frames are tiles of a total pixel matrix.
///
/// # Examples
///
/// A 4x4 matrix made of four 2x2 frames. Positions come from
/// `PlanePositionSlideSequence`; without them the tiles are laid out row-major.
///
/// ```
/// use radicom::model::dataset::Dataset;
/// use radicom::model::vr::Vr;
/// use radicom::pixel::PixelData;
/// use radicom::render::tiled::TiledImage;
/// use radicom::render::PixelRect;
/// use radicom::Tag;
///
/// # fn demo() -> Result<(), radicom::Error> {
/// let mut dataset = Dataset::new();
/// dataset.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
/// dataset.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
/// dataset.insert_value(Tag::ROWS, 2u16);
/// dataset.insert_value(Tag::COLUMNS, 2u16);
/// dataset.insert_value(Tag::BITS_ALLOCATED, 8u16);
/// dataset.insert_value(Tag::BITS_STORED, 8u16);
/// dataset.insert_value(Tag::HIGH_BIT, 7u16);
/// dataset.insert_str(Tag::NUMBER_OF_FRAMES, Vr::Is, "4");
/// dataset.insert_value(Tag::TOTAL_PIXEL_MATRIX_COLUMNS, 4u16);
/// dataset.insert_value(Tag::TOTAL_PIXEL_MATRIX_ROWS, 4u16);
/// dataset.insert_str(Tag::WINDOW_CENTER, Vr::Ds, "128");
/// dataset.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, "256");
/// dataset.set_transfer_syntax(
///     radicom::model::transfer_syntax::syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone(),
/// );
/// let mut pixels = PixelData::create_new(&mut dataset)?;
/// for value in [10u8, 40, 70, 100] {
///     pixels.add_frame([value; 4])?;
/// }
/// // 1-based positions in DICOM: (1,1), (3,1), (1,3), (3,3).
/// let groups = dataset.insert_sequence(Tag::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE);
/// for (column, row) in [(1u16, 1u16), (3, 1), (1, 3), (3, 3)] {
///     let mut group = Dataset::new();
///     let mut position = Dataset::new();
///     position.insert_value(Tag::COLUMN_POSITION_IN_TOTAL_IMAGE_PIXEL_MATRIX, column);
///     position.insert_value(Tag::ROW_POSITION_IN_TOTAL_IMAGE_PIXEL_MATRIX, row);
///     group.insert_sequence(Tag::PLANE_POSITION_SLIDE_SEQUENCE).push(position);
///     groups.push(group);
/// }
///
/// let tiled = TiledImage::from_dataset(&dataset)?;
/// assert_eq!((tiled.columns(), tiled.rows()), (4, 4));
/// assert_eq!(tiled.tiles()[1].origin, (2, 0));
///
/// // Compose the whole matrix (or a sub-region with `render_region_into`).
/// let region = tiled.render_region(PixelRect::new(0, 0, 4, 4))?;
/// assert_eq!((region.width(), region.height()), (4, 4));
/// # Ok(())
/// # }
/// # demo().unwrap();
/// ```
#[derive(Debug, Clone)]
pub struct TiledImage<'a> {
    dataset: &'a Dataset,
    columns: u32,
    rows: u32,
    tiles: Vec<Tile>,
}

impl<'a> TiledImage<'a> {
    /// Reads the total pixel matrix and per-frame tile positions.
    ///
    /// Positions come from `PlanePositionSlideSequence` in the per-frame
    /// functional groups (1-based in DICOM, stored 0-based here). A dataset
    /// without positions is laid out row-major using the tile size.
    pub fn from_dataset(dataset: &'a Dataset) -> Result<Self, Error> {
        let columns = dataset
            .get::<u32>(Tag::TOTAL_PIXEL_MATRIX_COLUMNS)
            .map_err(|_| Error::other("a whole-slide image needs TotalPixelMatrixColumns"))?;
        let rows = dataset
            .get::<u32>(Tag::TOTAL_PIXEL_MATRIX_ROWS)
            .map_err(|_| Error::other("a whole-slide image needs TotalPixelMatrixRows"))?;
        let pixel = PixelDataRef::from_dataset(dataset)?;
        let frame_count = pixel.number_of_frames();
        let tile_width = pixel.width();
        let tile_height = pixel.height();
        if tile_width == 0 || tile_height == 0 || frame_count == 0 {
            return Err(Error::other("a whole-slide image has no tiles"));
        }
        if frame_count > MAX_TILES {
            return Err(Error::other(format!(
                "a whole-slide image declares {frame_count} frames, above the {MAX_TILES}-tile limit"
            )));
        }
        let per_row = columns.div_ceil(tile_width).max(1);
        let mut tiles = Vec::with_capacity((frame_count as usize).min(4096));
        for frame in 0..frame_count {
            let groups = FunctionalGroupValues::new(dataset, frame);
            let column = groups
                .element(Tag::COLUMN_POSITION_IN_TOTAL_IMAGE_PIXEL_MATRIX)
                .and_then(|element| element.first::<u32>().ok());
            let row = groups
                .element(Tag::ROW_POSITION_IN_TOTAL_IMAGE_PIXEL_MATRIX)
                .and_then(|element| element.first::<u32>().ok());
            let origin = match (column, row) {
                (Some(column), Some(row)) => (column.saturating_sub(1), row.saturating_sub(1)),
                _ => (
                    (frame % per_row)
                        .checked_mul(tile_width)
                        .ok_or_else(|| Error::other("a row-major tile position overflows"))?,
                    (frame / per_row)
                        .checked_mul(tile_height)
                        .ok_or_else(|| Error::other("a row-major tile position overflows"))?,
                ),
            };
            tiles.push(Tile {
                frame,
                origin,
                width: tile_width,
                height: tile_height,
            });
        }
        Ok(TiledImage {
            dataset,
            columns,
            rows,
            tiles,
        })
    }

    /// Total pixel matrix width.
    pub fn columns(&self) -> u32 {
        self.columns
    }

    /// Total pixel matrix height.
    pub fn rows(&self) -> u32 {
        self.rows
    }

    /// Tiles in dataset frame order.
    pub fn tiles(&self) -> &[Tile] {
        &self.tiles
    }

    /// Composes the `rect` region of the total pixel matrix into one BGRA image.
    pub fn render_region(&self, rect: PixelRect) -> Result<RawImage, Error> {
        let (x_end, y_end) = self.validate_region(rect)?;
        let bytes = region_bytes(rect.width, rect.height)?;
        let mut output = RawImage::new(rect.width, rect.height, vec![0u8; bytes]);
        for tile in &self.tiles {
            let left = tile.origin.0.max(rect.x);
            let top = tile.origin.1.max(rect.y);
            let right = tile_end(tile.origin.0, tile.width, x_end)?;
            let bottom = tile_end(tile.origin.1, tile.height, y_end)?;
            if left >= right || top >= bottom {
                continue;
            }
            let tile_image = DicomImage::from_dataset_frame(self.dataset, tile.frame)?
                .render_frame(tile.frame)?;
            let copy_width = (right - left) as usize * 4;
            let source_stride = tile.width as usize * 4;
            let target_stride = rect.width as usize * 4;
            for row in top..bottom {
                let source_row = (row - tile.origin.1) as usize;
                let source_start = source_row * source_stride + (left - tile.origin.0) as usize * 4;
                let target_row = (row - rect.y) as usize;
                let target_start = target_row * target_stride + (left - rect.x) as usize * 4;
                output.as_bytes_mut()[target_start..target_start + copy_width].copy_from_slice(
                    &tile_image.as_bytes()[source_start..source_start + copy_width],
                );
            }
        }
        Ok(output)
    }

    /// Composes `rect` and writes it as rows into `sink`.
    ///
    /// The layout is always BGRA: tile composition is a convenience path, not a
    /// format-negotiating renderer.
    pub fn render_region_into(
        &self,
        rect: PixelRect,
        sink: &mut dyn ImageSink,
    ) -> Result<(), Error> {
        if sink.preferred_format() != RowFormat::Bgra8 {
            return Err(Error::other("tile composition needs a BGRA8 sink"));
        }
        let (x_end, _y_end) = self.validate_region(rect)?;
        let info = ImageInfo::from_dataset(
            self.dataset,
            self.tiles.first().map_or(0, |tile| tile.frame),
        )?;
        let color = !matches!(
            info.photometric,
            crate::pixel::photometric::PhotometricInterpretation::Monochrome1
                | crate::pixel::photometric::PhotometricInterpretation::Monochrome2
        );
        sink.begin(
            &info,
            ImageLayout {
                width: rect.width,
                height: rect.height,
                origin: (rect.x, rect.y),
                format: RowFormat::Bgra8,
                color,
            },
        )?;
        // Compose in bands so a tall region never holds its whole pixel buffer.
        const BAND_ROWS: u32 = 256;
        let mut row = 0;
        while row < rect.height {
            let rows = BAND_ROWS.min(rect.height - row);
            let band_top = rect.y + row;
            let band_bottom = band_top + rows;
            let band_bytes = region_bytes(rect.width, rows)?;
            let row_bytes = band_bytes / rows as usize;
            let mut band = vec![0u8; band_bytes];
            for tile in &self.tiles {
                let left = tile.origin.0.max(rect.x);
                let top = tile.origin.1.max(band_top);
                let right = tile_end(tile.origin.0, tile.width, x_end)?;
                let bottom = tile_end(tile.origin.1, tile.height, band_bottom)?;
                if left >= right || top >= bottom {
                    continue;
                }
                let tile_image = DicomImage::from_dataset_frame(self.dataset, tile.frame)?
                    .render_frame(tile.frame)?;
                let copy_width = (right - left) as usize * 4;
                let source_stride = tile.width as usize * 4;
                for source_row in top..bottom {
                    let source_start = (source_row - tile.origin.1) as usize * source_stride
                        + (left - tile.origin.0) as usize * 4;
                    let target_start =
                        (source_row - band_top) as usize * row_bytes + (left - rect.x) as usize * 4;
                    band[target_start..target_start + copy_width].copy_from_slice(
                        &tile_image.as_bytes()[source_start..source_start + copy_width],
                    );
                }
            }
            for y in 0..rows {
                let start = y as usize * row_bytes;
                sink.row(row + y, &band[start..start + row_bytes])?;
            }
            row += rows;
        }
        sink.end()
    }

    fn validate_region(&self, rect: PixelRect) -> Result<(u32, u32), Error> {
        if rect.width == 0 || rect.height == 0 {
            return Err(Error::other("the tile region is empty"));
        }
        let x_end = rect
            .x
            .checked_add(rect.width)
            .ok_or_else(|| Error::other("the tile region overflows"))?;
        let y_end = rect
            .y
            .checked_add(rect.height)
            .ok_or_else(|| Error::other("the tile region overflows"))?;
        if x_end > self.columns || y_end > self.rows {
            return Err(Error::other(format!(
                "region {}x{} at ({}, {}) exceeds the {}x{} matrix",
                rect.width, rect.height, rect.x, rect.y, self.columns, self.rows
            )));
        }
        Ok((x_end, y_end))
    }
}

/// Checked BGRA byte length of a `width` x `height` region, capped at
/// [`MAX_REGION_BYTES`].
fn region_bytes(width: u32, height: u32) -> Result<usize, Error> {
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .filter(|&bytes| bytes <= MAX_REGION_BYTES)
        .ok_or_else(|| {
            Error::other(format!(
                "a {width}x{height} tile region exceeds the {MAX_REGION_BYTES}-byte limit"
            ))
        })
}

/// Clamps a tile's end coordinate (`origin + size`) to `limit`.
fn tile_end(origin: u32, size: u32, limit: u32) -> Result<u32, Error> {
    origin
        .checked_add(size)
        .ok_or_else(|| Error::other("a tile extends past the pixel matrix coordinates"))
        .map(|end| end.min(limit))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::model::buffer::{MemoryBuffer, SharedBuffer};
    use crate::model::element::DicomElement;
    use crate::model::item::DicomItem;
    use crate::model::transfer_syntax::syntaxes;
    use crate::model::vr::Vr;

    fn tile_dataset(with_positions: bool) -> Dataset {
        let mut ds = Dataset::new();
        ds.insert_value(Tag::SAMPLES_PER_PIXEL, 1u16);
        ds.insert_str(Tag::PHOTOMETRIC_INTERPRETATION, Vr::Cs, "MONOCHROME2");
        ds.insert_value(Tag::ROWS, 2u16);
        ds.insert_value(Tag::COLUMNS, 2u16);
        ds.insert_value(Tag::BITS_ALLOCATED, 8u16);
        ds.insert_value(Tag::BITS_STORED, 8u16);
        ds.insert_value(Tag::HIGH_BIT, 7u16);
        ds.insert_value(Tag::PIXEL_REPRESENTATION, 0u16);
        ds.insert_str(Tag::NUMBER_OF_FRAMES, Vr::Is, "4");
        ds.insert_value(Tag::TOTAL_PIXEL_MATRIX_COLUMNS, 4u16);
        ds.insert_value(Tag::TOTAL_PIXEL_MATRIX_ROWS, 4u16);
        ds.insert_str(Tag::WINDOW_CENTER, Vr::Ds, "128");
        ds.insert_str(Tag::WINDOW_WIDTH, Vr::Ds, "256");
        let mut pixels = Vec::new();
        for value in [10u8, 40, 70, 100] {
            pixels.extend([value; 4]);
        }
        let buffer: SharedBuffer = Arc::new(MemoryBuffer::from(pixels));
        ds.insert_or_update(DicomItem::Element(DicomElement::new_bytes(
            Tag::PIXEL_DATA,
            Vr::Ob,
            buffer,
        )));
        if with_positions {
            let groups = ds.insert_sequence(Tag::PER_FRAME_FUNCTIONAL_GROUPS_SEQUENCE);
            for (column, row) in [(1u16, 1u16), (3, 1), (1, 3), (3, 3)] {
                let mut group = Dataset::new();
                let plane = group.insert_sequence(Tag::PLANE_POSITION_SLIDE_SEQUENCE);
                let mut position = Dataset::new();
                position.insert_value(Tag::COLUMN_POSITION_IN_TOTAL_IMAGE_PIXEL_MATRIX, column);
                position.insert_value(Tag::ROW_POSITION_IN_TOTAL_IMAGE_PIXEL_MATRIX, row);
                plane.push(position);
                groups.push(group);
            }
        }
        ds.set_transfer_syntax(syntaxes::EXPLICIT_VR_LITTLE_ENDIAN.clone());
        ds
    }

    fn grey_at(image: &RawImage, x: u32, y: u32) -> u8 {
        let start = (y as usize * image.width() as usize + x as usize) * 4;
        image.as_bytes()[start]
    }

    #[test]
    fn reads_tile_positions_from_functional_groups() {
        let ds = tile_dataset(true);
        let tiled = TiledImage::from_dataset(&ds).unwrap();
        assert_eq!((tiled.columns(), tiled.rows()), (4, 4));
        let origins: Vec<(u32, u32)> = tiled.tiles().iter().map(|tile| tile.origin).collect();
        assert_eq!(origins, vec![(0, 0), (2, 0), (0, 2), (2, 2)]);
        assert!(tiled
            .tiles()
            .iter()
            .all(|tile| tile.width == 2 && tile.height == 2));
    }

    #[test]
    fn composes_a_region_across_four_tiles() {
        let ds = tile_dataset(true);
        let tiled = TiledImage::from_dataset(&ds).unwrap();
        let region = tiled.render_region(PixelRect::new(1, 1, 2, 2)).unwrap();
        assert_eq!((region.width(), region.height()), (2, 2));
        // Window centre 128 / width 256 maps the stored value straight through.
        assert_eq!(grey_at(&region, 0, 0), 10);
        assert_eq!(grey_at(&region, 1, 0), 40);
        assert_eq!(grey_at(&region, 0, 1), 70);
        assert_eq!(grey_at(&region, 1, 1), 100);
    }

    #[test]
    fn missing_positions_fall_back_to_row_major() {
        let ds = tile_dataset(false);
        let tiled = TiledImage::from_dataset(&ds).unwrap();
        let origins: Vec<(u32, u32)> = tiled.tiles().iter().map(|tile| tile.origin).collect();
        assert_eq!(origins, vec![(0, 0), (2, 0), (0, 2), (2, 2)]);
    }

    #[test]
    fn region_into_reports_its_origin_and_rows() {
        struct Recording {
            origin: Option<(u32, u32)>,
            rows: Vec<Vec<u8>>,
        }
        impl ImageSink for Recording {
            fn begin(&mut self, _info: &ImageInfo, layout: ImageLayout) -> Result<(), Error> {
                self.origin = Some(layout.origin);
                Ok(())
            }
            fn row(&mut self, _y: u32, row: &[u8]) -> Result<(), Error> {
                self.rows.push(row.to_vec());
                Ok(())
            }
            fn end(&mut self) -> Result<(), Error> {
                Ok(())
            }
        }

        let ds = tile_dataset(true);
        let tiled = TiledImage::from_dataset(&ds).unwrap();
        let mut sink = Recording {
            origin: None,
            rows: Vec::new(),
        };
        tiled
            .render_region_into(PixelRect::new(1, 1, 2, 2), &mut sink)
            .unwrap();
        assert_eq!(sink.origin, Some((1, 1)));
        assert_eq!(sink.rows.len(), 2);
        let expected = tiled.render_region(PixelRect::new(1, 1, 2, 2)).unwrap();
        assert_eq!(sink.rows.concat(), expected.as_bytes());
    }

    #[test]
    fn a_region_outside_the_matrix_is_an_error() {
        let ds = tile_dataset(true);
        let tiled = TiledImage::from_dataset(&ds).unwrap();
        assert!(tiled.render_region(PixelRect::new(3, 3, 2, 2)).is_err());
    }

    #[test]
    fn a_region_larger_than_the_buffer_cap_is_an_error() {
        let mut ds = tile_dataset(true);
        ds.insert_value(Tag::TOTAL_PIXEL_MATRIX_COLUMNS, 100_000u32);
        ds.insert_value(Tag::TOTAL_PIXEL_MATRIX_ROWS, 100_000u32);
        let tiled = TiledImage::from_dataset(&ds).unwrap();
        // 100_000 x 100_000 BGRA is 40 GB: valid coordinates, absurd allocation.
        let err = tiled
            .render_region(PixelRect::new(0, 0, 100_000, 100_000))
            .unwrap_err();
        assert!(err.to_string().contains("limit"), "unexpected error: {err}");
    }

    #[test]
    fn a_tile_end_past_u32_does_not_wrap() {
        assert_eq!(tile_end(2, 2, 4).unwrap(), 4);
        assert_eq!(tile_end(1, 2, 4).unwrap(), 3);
        assert!(tile_end(u32::MAX, 2, 4).is_err());
    }

    #[test]
    fn a_dataset_without_the_matrix_tags_is_rejected() {
        let mut ds = tile_dataset(true);
        ds.remove(&Tag::TOTAL_PIXEL_MATRIX_COLUMNS);
        assert!(TiledImage::from_dataset(&ds).is_err());
    }

    #[test]
    fn an_absurd_frame_count_is_rejected_before_the_tile_list_grows() {
        let mut ds = tile_dataset(true);
        ds.insert_str(Tag::NUMBER_OF_FRAMES, Vr::Is, "4000000000");
        let err = TiledImage::from_dataset(&ds).unwrap_err();
        assert!(
            err.to_string().contains("tile limit"),
            "unexpected error: {err}"
        );
    }
}
