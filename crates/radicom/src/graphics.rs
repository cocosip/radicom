//! Annotation and GSPS graphic rasterizer (design §13 F6).
//!
//! Vector graphics are drawn onto an already rendered [`RawImage`] (BGRA), after
//! the pixel pipeline. Objects are in image pixel coordinates; anything outside
//! the image is clipped. The GSPS reader maps `Graphic Annotation Sequence`
//! items to these objects; text uses a built-in 5x7 bitmap font, so there is no
//! font dependency.

use crate::model::dataset::Dataset;
use crate::pixel::Color32;
use crate::render::RawImage;
use crate::sr::{ContentItem, ContentValue, GraphicType};
use crate::Tag;

/// Default annotation colour (yellow).
pub const ANNOTATION_COLOR: Color32 = Color32::new(255, 255, 0);

/// A polyline (or a single point when it has one vertex).
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct Polyline {
    /// Vertices in image pixels.
    pub points: Vec<(i32, i32)>,
    /// Line colour.
    pub color: Color32,
    /// Line width in pixels (`0` is treated as `1`).
    pub thickness: u32,
    /// Draw the closing segment from the last vertex to the first.
    pub closed: bool,
}

impl Polyline {
    /// Builds a one-pixel polyline.
    pub fn new(points: Vec<(i32, i32)>, color: Color32) -> Self {
        Polyline {
            points,
            color,
            thickness: 1,
            closed: false,
        }
    }
}

/// An axis-aligned rectangle.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct Rectangle {
    /// Top-left corner in image pixels.
    pub top_left: (i32, i32),
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Border/fill colour.
    pub color: Color32,
    /// Border width (`0` is treated as `1`).
    pub thickness: u32,
    /// Fill the interior instead of drawing only the border.
    pub filled: bool,
}

impl Rectangle {
    /// Builds a one-pixel border rectangle.
    pub fn new(top_left: (i32, i32), width: u32, height: u32, color: Color32) -> Self {
        Rectangle {
            top_left,
            width,
            height,
            color,
            thickness: 1,
            filled: false,
        }
    }
}

/// An axis-aligned ellipse fitted into a bounding box.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct Ellipse {
    /// Top-left corner of the bounding box in image pixels.
    pub top_left: (i32, i32),
    /// Bounding-box width in pixels.
    pub width: u32,
    /// Bounding-box height in pixels.
    pub height: u32,
    /// Border/fill colour.
    pub color: Color32,
    /// Fill the interior instead of drawing only the outline.
    pub filled: bool,
}

impl Ellipse {
    /// Builds an unfilled ellipse.
    pub fn new(top_left: (i32, i32), width: u32, height: u32, color: Color32) -> Self {
        Ellipse {
            top_left,
            width,
            height,
            color,
            filled: false,
        }
    }
}

/// A text annotation drawn with the built-in bitmap font.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct Text {
    /// Top-left position in image pixels.
    pub position: (i32, i32),
    /// Text; lowercase letters are drawn as uppercase.
    pub text: String,
    /// Text colour.
    pub color: Color32,
    /// Integer scale (each font pixel becomes `scale`x`scale`).
    pub scale: u32,
}

impl Text {
    /// Builds a one-pixel text annotation.
    pub fn new(position: (i32, i32), text: impl Into<String>, color: Color32) -> Self {
        Text {
            position,
            text: text.into(),
            color,
            scale: 1,
        }
    }
}

/// One vector annotation.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum GraphicObject {
    /// A polyline or point.
    Polyline(Polyline),
    /// A rectangle.
    Rectangle(Rectangle),
    /// An ellipse.
    Ellipse(Ellipse),
    /// A text annotation.
    Text(Text),
}

impl GraphicObject {
    /// Reads the GSPS `Graphic Annotation Sequence` of `dataset`.
    ///
    /// Coordinates are used as image pixels (the caller supplies the rendered
    /// coordinate space); a malformed object is skipped. Text without a
    /// bounding box is placed at `(0, 0)`.
    pub fn from_gsps(dataset: &Dataset) -> Vec<GraphicObject> {
        Self::from_gsps_with_color(dataset, ANNOTATION_COLOR)
    }

    /// Like [`Self::from_gsps`] with an explicit annotation colour.
    pub fn from_gsps_with_color(dataset: &Dataset, color: Color32) -> Vec<GraphicObject> {
        let Ok(annotations) = dataset.get_sequence(Tag::GRAPHIC_ANNOTATION_SEQUENCE) else {
            return Vec::new();
        };
        let mut objects = Vec::new();
        for annotation in annotations.items() {
            if let Ok(texts) = annotation.get_sequence(Tag::TEXT_OBJECT_SEQUENCE) {
                for item in texts.items() {
                    let Ok(value) = item.get_str(Tag::UNFORMATTED_TEXT_VALUE) else {
                        continue;
                    };
                    let x = item
                        .get_at::<f64>(Tag::BOUNDING_BOX_TOP_LEFT_HAND_CORNER, 0)
                        .unwrap_or(0.0);
                    let y = item
                        .get_at::<f64>(Tag::BOUNDING_BOX_TOP_LEFT_HAND_CORNER, 1)
                        .unwrap_or(0.0);
                    objects.push(GraphicObject::Text(Text::new(
                        (x.round() as i32, y.round() as i32),
                        value,
                        color,
                    )));
                }
            }
            let Ok(graphics) = annotation.get_sequence(Tag::GRAPHIC_OBJECT_SEQUENCE) else {
                continue;
            };
            for item in graphics.items() {
                let Ok(kind) = item.get_str(Tag::GRAPHIC_TYPE) else {
                    continue;
                };
                let points = graphic_points(item);
                let filled = item.try_get_str_ref(Tag::GRAPHIC_FILLED) == Some("Y");
                match kind.as_str() {
                    "POLYLINE" | "INTERPOLATED" => {
                        if !points.is_empty() {
                            objects.push(GraphicObject::Polyline(Polyline::new(points, color)));
                        }
                    }
                    "POINT" => {
                        for point in points {
                            objects
                                .push(GraphicObject::Polyline(Polyline::new(vec![point], color)));
                        }
                    }
                    "CIRCLE" | "ELLIPSE" => {
                        if let Some(mut ellipse) = ellipse_from_points(&kind, &points, color) {
                            ellipse.filled = filled;
                            objects.push(GraphicObject::Ellipse(ellipse));
                        }
                    }
                    _ => {}
                }
            }
        }
        objects
    }

    /// Maps SR `SCOORD` content items to graphic objects, recursively.
    ///
    /// POLYLINE becomes an open polyline, POINT/MULTIPOINT become points,
    /// CIRCLE uses its centre and perimeter point, and ELLIPSE uses the four
    /// axis end points. SCOORD3D has no 2D placement and is skipped.
    pub fn from_sr(content: &ContentItem) -> Vec<GraphicObject> {
        let mut objects = Vec::new();
        collect_sr(content, ANNOTATION_COLOR, &mut objects);
        objects
    }
}

fn collect_sr(item: &ContentItem, color: Color32, objects: &mut Vec<GraphicObject>) {
    if let Some(ContentValue::Scoord(coordinates)) = item.value() {
        let points: Vec<(i32, i32)> = coordinates
            .points
            .iter()
            .map(|(column, row)| (column.round() as i32, row.round() as i32))
            .collect();
        match coordinates.graphic_type {
            GraphicType::Polyline => {
                if !points.is_empty() {
                    objects.push(GraphicObject::Polyline(Polyline::new(points, color)));
                }
            }
            GraphicType::Point | GraphicType::Multipoint => {
                for point in points {
                    objects.push(GraphicObject::Polyline(Polyline::new(vec![point], color)));
                }
            }
            GraphicType::Circle | GraphicType::Ellipse => {
                if let Some(ellipse) =
                    ellipse_from_points(coordinates.graphic_type.as_str(), &points, color)
                {
                    objects.push(GraphicObject::Ellipse(ellipse));
                }
            }
        }
    }
    for child in item.children() {
        collect_sr(&child, color, objects);
    }
}

/// Builds a bbox ellipse from a CIRCLE (centre + perimeter) or ELLIPSE (four
/// axis end points) graphic.
fn ellipse_from_points(kind: &str, points: &[(i32, i32)], color: Color32) -> Option<Ellipse> {
    let (centre, rx, ry) = match kind {
        "CIRCLE" if points.len() >= 2 => {
            let centre = points[0];
            let radius = distance(centre, points[1]);
            (centre, radius, radius)
        }
        "ELLIPSE" if points.len() >= 4 => {
            let centre = midpoint(points[0], points[1]);
            (
                centre,
                distance(points[0], points[1]) / 2.0,
                distance(points[2], points[3]) / 2.0,
            )
        }
        _ => return None,
    };
    if rx <= 0.5 || ry <= 0.5 {
        return None;
    }
    let left = (f64::from(centre.0) - rx).round() as i32;
    let top = (f64::from(centre.1) - ry).round() as i32;
    Some(Ellipse::new(
        (left, top),
        (rx * 2.0).round().max(1.0) as u32,
        (ry * 2.0).round().max(1.0) as u32,
        color,
    ))
}

fn midpoint(first: (i32, i32), second: (i32, i32)) -> (i32, i32) {
    (
        ((i64::from(first.0) + i64::from(second.0)) as f64 / 2.0).round() as i32,
        ((i64::from(first.1) + i64::from(second.1)) as f64 / 2.0).round() as i32,
    )
}

fn distance(first: (i32, i32), second: (i32, i32)) -> f64 {
    let dx = (i64::from(second.0) - i64::from(first.0)) as f64;
    let dy = (i64::from(second.1) - i64::from(first.1)) as f64;
    dx.hypot(dy)
}

fn graphic_points(item: &Dataset) -> Vec<(i32, i32)> {
    let Ok(element) = item.get_element(Tag::GRAPHIC_DATA) else {
        return Vec::new();
    };
    let count = element.count();
    let mut points = Vec::with_capacity(count / 2);
    let mut index = 0;
    while index + 1 < count {
        let Ok(x) = item.get_at::<f64>(Tag::GRAPHIC_DATA, index) else {
            break;
        };
        let Ok(y) = item.get_at::<f64>(Tag::GRAPHIC_DATA, index + 1) else {
            break;
        };
        points.push((x.round() as i32, y.round() as i32));
        index += 2;
    }
    points
}

/// Draws every object onto `image`, clipping to its bounds.
///
/// # Examples
///
/// ```
/// use radicom::graphics::{rasterize, GraphicObject, Polyline};
/// use radicom::pixel::Color32;
/// use radicom::render::RawImage;
///
/// let mut image = RawImage::new(2, 2, vec![0; 2 * 2 * 4]);
/// let red = Color32::new(255, 0, 0);
/// let line = GraphicObject::Polyline(Polyline::new(vec![(0, 0), (1, 0)], red));
/// rasterize(&mut image, &[line]);
/// assert_eq!(&image.as_bytes()[..4], &[0, 0, 255, 255]); // BGRA
/// ```
pub fn rasterize(image: &mut RawImage, objects: &[GraphicObject]) {
    for object in objects {
        match object {
            GraphicObject::Polyline(line) => draw_polyline(image, line),
            GraphicObject::Rectangle(rect) => draw_rectangle(image, rect),
            GraphicObject::Ellipse(ellipse) => draw_ellipse(image, ellipse),
            GraphicObject::Text(text) => draw_text(image, text),
        }
    }
}

fn put_pixel(image: &mut RawImage, x: i64, y: i64, color: Color32) {
    if x < 0 || y < 0 || x >= i64::from(image.width()) || y >= i64::from(image.height()) {
        return;
    }
    let index = (y as usize * image.width() as usize + x as usize) * 4;
    let bytes = image.as_bytes_mut();
    bytes[index] = color.b;
    bytes[index + 1] = color.g;
    bytes[index + 2] = color.r;
    bytes[index + 3] = 0xFF;
}

fn stamp(image: &mut RawImage, x: i64, y: i64, thickness: u32, color: Color32) {
    let thickness = i64::from(thickness.max(1));
    let start = -thickness / 2;
    for dy in start..start + thickness {
        for dx in start..start + thickness {
            put_pixel(image, x + dx, y + dy, color);
        }
    }
}

fn point(position: (i32, i32)) -> (i64, i64) {
    (i64::from(position.0), i64::from(position.1))
}

fn draw_line(
    image: &mut RawImage,
    from: (i64, i64),
    to: (i64, i64),
    thickness: u32,
    color: Color32,
) {
    // A GSPS point may legally sit far outside the image; walking every
    // off-image pixel would take billions of steps, so the segment is clipped
    // to the image grown by the stamp size first.
    let Some((from, to)) = visible_segment(image, from, to, thickness) else {
        return;
    };
    let (mut x, mut y) = from;
    let (x1, y1) = to;
    let dx = (x1 - x).abs();
    let dy = -(y1 - y).abs();
    let sx = if x < x1 { 1 } else { -1 };
    let sy = if y < y1 { 1 } else { -1 };
    let mut error = dx + dy;
    loop {
        stamp(image, x, y, thickness, color);
        if x == x1 && y == y1 {
            break;
        }
        let doubled = 2 * error;
        if doubled >= dy {
            error += dy;
            x += sx;
        }
        if doubled <= dx {
            error += dx;
            y += sy;
        }
    }
}

/// Clips `from`→`to` to the image grown by the stamp size.
///
/// Every stamp that can touch a visible pixel has its origin in that rectangle,
/// so pixels are unchanged; a segment entirely outside it is `None`. A segment
/// that leaves the image is clipped, so its entry/exit pixel can differ by one
/// from an unclipped walk of the whole segment.
fn visible_segment(
    image: &RawImage,
    from: (i64, i64),
    to: (i64, i64),
    thickness: u32,
) -> Option<((i64, i64), (i64, i64))> {
    let margin = i64::from(thickness) + 1;
    let x_min = -margin;
    let y_min = -margin;
    let x_max = i64::from(image.width()) + margin;
    let y_max = i64::from(image.height()) + margin;
    let (x0, y0) = from;
    let (x1, y1) = to;
    let dx = (x1 - x0) as f64;
    let dy = (y1 - y0) as f64;
    let mut low = 0.0f64;
    let mut high = 1.0f64;
    for (p, q) in [
        (-dx, (x0 - x_min) as f64),
        (dx, (x_max - x0) as f64),
        (-dy, (y0 - y_min) as f64),
        (dy, (y_max - y0) as f64),
    ] {
        if p == 0.0 {
            if q < 0.0 {
                return None;
            }
            continue;
        }
        let ratio = q / p;
        if p < 0.0 {
            if ratio > high {
                return None;
            }
            low = low.max(ratio);
        } else {
            if ratio < low {
                return None;
            }
            high = high.min(ratio);
        }
    }
    let at = |t: f64| {
        (
            (x0 as f64 + dx * t).round() as i64,
            (y0 as f64 + dy * t).round() as i64,
        )
    };
    Some((at(low), at(high)))
}

fn draw_polyline(image: &mut RawImage, line: &Polyline) {
    if line.points.is_empty() {
        return;
    }
    if line.points.len() == 1 {
        stamp(
            image,
            i64::from(line.points[0].0),
            i64::from(line.points[0].1),
            line.thickness,
            line.color,
        );
        return;
    }
    for pair in line.points.windows(2) {
        draw_line(
            image,
            point(pair[0]),
            point(pair[1]),
            line.thickness,
            line.color,
        );
    }
    if line.closed {
        draw_line(
            image,
            point(*line.points.last().expect("non-empty")),
            point(line.points[0]),
            line.thickness,
            line.color,
        );
    }
}

fn fill_rectangle(image: &mut RawImage, rect: &Rectangle) {
    let left = i64::from(rect.top_left.0).max(0);
    let top = i64::from(rect.top_left.1).max(0);
    let right = (i64::from(rect.top_left.0) + i64::from(rect.width)).min(i64::from(image.width()));
    let bottom =
        (i64::from(rect.top_left.1) + i64::from(rect.height)).min(i64::from(image.height()));
    for y in top..bottom {
        for x in left..right {
            put_pixel(image, x, y, rect.color);
        }
    }
}

fn draw_rectangle(image: &mut RawImage, rect: &Rectangle) {
    if rect.filled {
        fill_rectangle(image, rect);
        return;
    }
    let thickness = rect.thickness.max(1);
    let left = i64::from(rect.top_left.0);
    let top = i64::from(rect.top_left.1);
    let right = left + i64::from(rect.width);
    let bottom = top + i64::from(rect.height);
    draw_line(image, (left, top), (right, top), thickness, rect.color);
    draw_line(image, (right, top), (right, bottom), thickness, rect.color);
    draw_line(
        image,
        (right, bottom),
        (left, bottom),
        thickness,
        rect.color,
    );
    draw_line(image, (left, bottom), (left, top), thickness, rect.color);
}

fn draw_ellipse(image: &mut RawImage, ellipse: &Ellipse) {
    let left = f64::from(ellipse.top_left.0);
    let top = f64::from(ellipse.top_left.1);
    let top_pixel = i64::from(ellipse.top_left.1);
    let rx = ellipse.width as f64 / 2.0;
    let ry = ellipse.height as f64 / 2.0;
    if rx <= 0.0 || ry <= 0.0 {
        return;
    }
    let cx = left + rx;
    let cy = top + ry;
    // Rows outside the image are clipped anyway; skipping them also bounds the
    // loop for a hostile (dataset-derived) bounding box.
    let first_row = (-top_pixel).max(0);
    let last_row = (i64::from(image.height()) - 1 - top_pixel).min(i64::from(ellipse.height));
    for y in first_row..=last_row {
        let dy = (top + y as f64 + 0.5 - cy) / ry;
        let inside = 1.0 - dy * dy;
        if inside < 0.0 {
            continue;
        }
        let span = rx * inside.sqrt();
        let x0 = (cx - span).round() as i64;
        let x1 = (cx + span).round() as i64;
        let pixel_y = top_pixel + y;
        if ellipse.filled {
            let first_column = x0.max(0);
            let last_column = x1.min(i64::from(image.width()) - 1);
            for x in first_column..=last_column {
                put_pixel(image, x, pixel_y, ellipse.color);
            }
        } else {
            put_pixel(image, x0, pixel_y, ellipse.color);
            put_pixel(image, x1, pixel_y, ellipse.color);
        }
    }
}

fn draw_text(image: &mut RawImage, text: &Text) {
    let scale = i64::from(text.scale.max(1));
    let mut cursor_x = i64::from(text.position.0);
    for character in text.text.chars() {
        let glyph = glyph(character);
        for (column, bits) in glyph.iter().enumerate() {
            for row in 0..7i64 {
                if bits & (1 << row) != 0 {
                    let x = cursor_x + column as i64 * scale;
                    let y = i64::from(text.position.1) + row * scale;
                    for dy in 0..scale {
                        for dx in 0..scale {
                            put_pixel(image, x + dx, y + dy, text.color);
                        }
                    }
                }
            }
        }
        cursor_x += 6 * scale;
    }
}

/// 5x7 bitmap glyph, one byte per column, bit `row` set.
fn glyph(character: char) -> &'static [u8; 5] {
    match character.to_ascii_uppercase() {
        '0' => &[0x3E, 0x51, 0x49, 0x45, 0x3E],
        '1' => &[0x00, 0x42, 0x7F, 0x40, 0x00],
        '2' => &[0x42, 0x61, 0x51, 0x49, 0x46],
        '3' => &[0x21, 0x41, 0x45, 0x4B, 0x31],
        '4' => &[0x18, 0x14, 0x12, 0x7F, 0x10],
        '5' => &[0x27, 0x45, 0x45, 0x45, 0x39],
        '6' => &[0x3C, 0x4A, 0x49, 0x49, 0x30],
        '7' => &[0x01, 0x71, 0x09, 0x05, 0x03],
        '8' => &[0x36, 0x49, 0x49, 0x49, 0x36],
        '9' => &[0x06, 0x49, 0x49, 0x29, 0x1E],
        'A' => &[0x7E, 0x11, 0x11, 0x11, 0x7E],
        'B' => &[0x7F, 0x49, 0x49, 0x49, 0x36],
        'C' => &[0x3E, 0x41, 0x41, 0x41, 0x22],
        'D' => &[0x7F, 0x41, 0x41, 0x22, 0x1C],
        'E' => &[0x7F, 0x49, 0x49, 0x49, 0x41],
        'F' => &[0x7F, 0x09, 0x09, 0x09, 0x01],
        'G' => &[0x3E, 0x41, 0x49, 0x49, 0x7A],
        'H' => &[0x7F, 0x08, 0x08, 0x08, 0x7F],
        'I' => &[0x00, 0x41, 0x7F, 0x41, 0x00],
        'J' => &[0x20, 0x40, 0x41, 0x3F, 0x01],
        'K' => &[0x7F, 0x08, 0x14, 0x22, 0x41],
        'L' => &[0x7F, 0x40, 0x40, 0x40, 0x40],
        'M' => &[0x7F, 0x02, 0x0C, 0x02, 0x7F],
        'N' => &[0x7F, 0x04, 0x08, 0x10, 0x7F],
        'O' => &[0x3E, 0x41, 0x41, 0x41, 0x3E],
        'P' => &[0x7F, 0x09, 0x09, 0x09, 0x06],
        'Q' => &[0x3E, 0x41, 0x51, 0x21, 0x5E],
        'R' => &[0x7F, 0x09, 0x19, 0x29, 0x46],
        'S' => &[0x46, 0x49, 0x49, 0x49, 0x31],
        'T' => &[0x01, 0x01, 0x7F, 0x01, 0x01],
        'U' => &[0x3F, 0x40, 0x40, 0x40, 0x3F],
        'V' => &[0x1F, 0x20, 0x40, 0x20, 0x1F],
        'W' => &[0x3F, 0x40, 0x38, 0x40, 0x3F],
        'X' => &[0x63, 0x14, 0x08, 0x14, 0x63],
        'Y' => &[0x07, 0x08, 0x70, 0x08, 0x07],
        'Z' => &[0x61, 0x51, 0x49, 0x45, 0x43],
        '.' => &[0x00, 0x00, 0x60, 0x00, 0x00],
        '-' => &[0x08, 0x08, 0x08, 0x08, 0x08],
        ':' => &[0x00, 0x36, 0x36, 0x00, 0x00],
        '/' => &[0x20, 0x10, 0x08, 0x04, 0x02],
        '+' => &[0x08, 0x08, 0x3E, 0x08, 0x08],
        '(' => &[0x00, 0x1C, 0x22, 0x41, 0x00],
        ')' => &[0x00, 0x41, 0x22, 0x1C, 0x00],
        '%' => &[0x62, 0x64, 0x08, 0x13, 0x23],
        ' ' => &[0x00, 0x00, 0x00, 0x00, 0x00],
        _ => &[0x02, 0x01, 0x51, 0x09, 0x06], // '?'
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::vr::Vr;

    fn blank(width: u32, height: u32) -> RawImage {
        RawImage::new(
            width,
            height,
            vec![0u8; width as usize * height as usize * 4],
        )
    }

    fn rgba(image: &RawImage, x: u32, y: u32) -> [u8; 4] {
        let start = (y as usize * image.width() as usize + x as usize) * 4;
        image.as_bytes()[start..start + 4].try_into().unwrap()
    }

    fn red() -> Color32 {
        Color32::new(255, 0, 0)
    }

    #[test]
    fn a_polyline_draws_its_segments() {
        let mut image = blank(8, 8);
        let mut line = Polyline::new(vec![(0, 0), (3, 3)], red());
        line.thickness = 1;
        rasterize(&mut image, &[GraphicObject::Polyline(line)]);
        assert_eq!(rgba(&image, 0, 0), [0, 0, 255, 255]);
        assert_eq!(rgba(&image, 2, 2), [0, 0, 255, 255]);
        assert_eq!(rgba(&image, 3, 3), [0, 0, 255, 255]);
        assert_eq!(rgba(&image, 2, 1), [0, 0, 0, 0]);
    }

    #[test]
    fn a_filled_rectangle_keeps_its_inside_and_clips_outside() {
        let mut image = blank(6, 6);
        let mut rect = Rectangle::new((1, 1), 3, 3, red());
        rect.filled = true;
        rasterize(&mut image, &[GraphicObject::Rectangle(rect)]);
        assert_eq!(rgba(&image, 2, 2), [0, 0, 255, 255]);
        assert_eq!(rgba(&image, 0, 0), [0, 0, 0, 0]);
        assert_eq!(rgba(&image, 5, 5), [0, 0, 0, 0]);
    }

    #[test]
    fn a_filled_ellipse_covers_its_centre_not_its_corner() {
        let mut image = blank(8, 8);
        let mut ellipse = Ellipse::new((1, 1), 6, 6, red());
        ellipse.filled = true;
        rasterize(&mut image, &[GraphicObject::Ellipse(ellipse)]);
        assert_eq!(rgba(&image, 4, 4), [0, 0, 255, 255]);
        assert_eq!(rgba(&image, 0, 0), [0, 0, 0, 0]);
    }

    #[test]
    fn text_uses_the_built_in_glyphs() {
        let mut image = blank(12, 10);
        rasterize(
            &mut image,
            &[GraphicObject::Text(Text::new((0, 0), "A", red()))],
        );
        // Glyph 'A', column 0 is 0x7E: rows 1..=6 are set.
        assert_eq!(rgba(&image, 0, 1), [0, 0, 255, 255]);
        assert_eq!(rgba(&image, 0, 0), [0, 0, 0, 0]);
    }

    #[test]
    fn extreme_coordinates_are_clipped_without_panicking() {
        let mut image = blank(8, 8);
        let mut rectangle = Rectangle::new((i32::MAX - 1, 0), 2, 4, red());
        rectangle.filled = true;
        let mut ellipse = Ellipse::new((0, i32::MAX - 1), 2, 3, red());
        ellipse.filled = true;
        rasterize(
            &mut image,
            &[
                GraphicObject::Rectangle(rectangle),
                GraphicObject::Ellipse(ellipse),
                GraphicObject::Text(Text::new((0, i32::MAX), "A", red())),
            ],
        );
        assert_eq!(rgba(&image, 0, 0), [0, 0, 0, 0]);
        assert_eq!(rgba(&image, 7, 7), [0, 0, 0, 0]);
    }

    #[test]
    fn extreme_graphic_points_do_not_overflow() {
        // Same-sign i32 extremes overflowed the old i32 midpoint math.
        let points = [(i32::MAX, 0), (i32::MAX, 1), (0, i32::MAX), (0, i32::MAX)];
        assert!(ellipse_from_points("ELLIPSE", &points, red()).is_none());
    }

    #[test]
    fn off_image_lines_do_not_walk_the_whole_coordinate_range() {
        let mut image = RawImage::new(4, 4, vec![0; 4 * 4 * 4]);
        // A segment that spans the whole i32 range just below the image used to
        // march ~4 billion pixels; the clip makes it a single range test.
        let started = std::time::Instant::now();
        draw_line(
            &mut image,
            (i64::from(i32::MIN), -5),
            (i64::from(i32::MAX), -5),
            1,
            red(),
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "an off-image segment must not walk its whole length"
        );
        assert!(image.as_bytes().iter().all(|byte| *byte == 0));

        // Crossing the image still paints the crossing row.
        draw_line(&mut image, (-1_000_000, 2), (1_000_000, 2), 1, red());
        assert!(
            image
                .as_bytes()
                .chunks(4)
                .filter(|pixel| pixel[2] != 0)
                .count()
                >= 4
        );
    }

    fn graphic_data(values: &[f32]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect()
    }

    #[test]
    fn gsps_objects_are_parsed_and_drawn() {
        let mut dataset = Dataset::new();
        let annotations = dataset.insert_sequence(Tag::GRAPHIC_ANNOTATION_SEQUENCE);
        let mut annotation = Dataset::new();

        let texts = annotation.insert_sequence(Tag::TEXT_OBJECT_SEQUENCE);
        let mut text = Dataset::new();
        text.insert_str(Tag::UNFORMATTED_TEXT_VALUE, Vr::Ut, "HI");
        texts.push(text);

        let graphics = annotation.insert_sequence(Tag::GRAPHIC_OBJECT_SEQUENCE);
        let mut polyline = Dataset::new();
        polyline.insert_str(Tag::GRAPHIC_TYPE, Vr::Cs, "POLYLINE");
        polyline.insert_value_with_vr(
            Tag::GRAPHIC_DATA,
            Vr::Fl,
            graphic_data(&[0.0, 0.0, 4.0, 4.0]),
        );
        graphics.push(polyline);
        annotations.push(annotation);

        let objects = GraphicObject::from_gsps(&dataset);
        assert_eq!(objects.len(), 2);
        assert!(matches!(objects[0], GraphicObject::Text(_)));
        assert!(matches!(objects[1], GraphicObject::Polyline(_)));

        let mut image = blank(8, 8);
        rasterize(&mut image, &objects);
        assert_eq!(rgba(&image, 4, 4), [0, 255, 255, 255], "default yellow");
        assert_ne!(
            rgba(&image, 0, 0),
            [0, 0, 0, 0],
            "the text starts at (0, 0)"
        );
    }

    #[test]
    fn sr_scoord_polylines_are_mapped_and_drawn() {
        use crate::sr::{CodeItem, Relationship, SpatialCoordinates};

        let coordinates =
            SpatialCoordinates::new(GraphicType::Polyline, &[(1.0, 1.0), (4.0, 4.0)]).unwrap();
        let item = ContentItem::scoord(
            CodeItem::new("1", "99TEST"),
            Relationship::Contains,
            coordinates,
        );
        let objects = GraphicObject::from_sr(&item);
        assert_eq!(objects.len(), 1);
        let mut image = blank(8, 8);
        rasterize(&mut image, &objects);
        assert_eq!(rgba(&image, 4, 4), [0, 255, 255, 255]);
        assert_eq!(rgba(&image, 0, 0), [0, 0, 0, 0]);
    }
}
