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

/// One tile placed in the total pixel matrix.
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
        let per_row = columns.div_ceil(tile_width).max(1);
        let mut tiles = Vec::with_capacity(frame_count as usize);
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
                    (frame % per_row) * tile_width,
                    (frame / per_row) * tile_height,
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
        let mut output = RawImage::new(
            rect.width,
            rect.height,
            vec![0u8; rect.width as usize * rect.height as usize * 4],
        );
        for tile in &self.tiles {
            let left = tile.origin.0.max(rect.x);
            let top = tile.origin.1.max(rect.y);
            let right = (tile.origin.0 + tile.width).min(x_end);
            let bottom = (tile.origin.1 + tile.height).min(y_end);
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
        let row_bytes = rect.width as usize * 4;
        // Compose in bands so a tall region never holds its whole pixel buffer.
        const BAND_ROWS: u32 = 256;
        let mut row = 0;
        while row < rect.height {
            let rows = BAND_ROWS.min(rect.height - row);
            let band_top = rect.y + row;
            let band_bottom = band_top + rows;
            let mut band = vec![0u8; rows as usize * row_bytes];
            for tile in &self.tiles {
                let left = tile.origin.0.max(rect.x);
                let top = tile.origin.1.max(band_top);
                let right = (tile.origin.0 + tile.width).min(x_end);
                let bottom = (tile.origin.1 + tile.height).min(band_bottom);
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
    fn a_dataset_without_the_matrix_tags_is_rejected() {
        let mut ds = tile_dataset(true);
        ds.remove(&Tag::TOTAL_PIXEL_MATRIX_COLUMNS);
        assert!(TiledImage::from_dataset(&ds).is_err());
    }
}
