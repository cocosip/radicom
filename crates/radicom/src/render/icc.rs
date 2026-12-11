//! ICC colour management for RGB display output (design §13 F2).
//!
//! This is a dependency-free input-profile transform applied in the D50 PCS,
//! adapted to D65 and encoded as sRGB. Three profile forms are decoded: the
//! common RGB matrix/TRC form (rXYZ/gXYZ/bXYZ + rTRC/gTRC/bTRC), LUT-based
//! `mft1`/`mft2` profiles (`A2B0`), and grayscale profiles (`kTRC`).

use crate::error::Error;
use crate::model::dataset::Dataset;
use crate::render::{ImageInfo, ImageLayout, ImageSink, RawImage, RowFormat};
use crate::Tag;

/// D50 → D65 chromatic adaptation (Bradford).
const D50_TO_D65: [[f64; 3]; 3] = [
    [0.955_576_6, -0.023_039_3, 0.063_163_6],
    [-0.028_289_5, 1.009_941_6, 0.021_007_7],
    [0.012_298_2, -0.020_483_0, 1.329_909_8],
];

/// XYZ (D65) → linear sRGB.
const XYZ_TO_SRGB: [[f64; 3]; 3] = [
    [3.240_454_2, -1.537_138_5, -0.498_531_4],
    [-0.969_266_0, 1.876_010_8, 0.041_556_0],
    [0.055_643_4, -0.204_025_9, 1.057_225_2],
];

/// One channel tone curve.
#[derive(Debug, Clone, PartialEq)]
enum ToneCurve {
    Identity,
    Gamma(f64),
    Table(Vec<u16>),
    Parametric(u16, Vec<f64>),
}

impl ToneCurve {
    fn decode(&self, value: f64) -> f64 {
        let value = value.clamp(0.0, 1.0);
        match self {
            ToneCurve::Identity => value,
            ToneCurve::Gamma(gamma) => value.powf(*gamma),
            ToneCurve::Table(table) => {
                if table.is_empty() {
                    return value;
                }
                let position = value * (table.len() - 1) as f64;
                let low = position.floor() as usize;
                let high = (low + 1).min(table.len() - 1);
                let fraction = position - low as f64;
                let low = f64::from(table[low]) / 65535.0;
                let high = f64::from(table[high]) / 65535.0;
                low + (high - low) * fraction
            }
            ToneCurve::Parametric(kind, params) => parametric(*kind, params, value),
        }
    }
}

fn parametric(kind: u16, params: &[f64], x: f64) -> f64 {
    match (kind, params) {
        (0, [g]) => x.powf(*g),
        (1, [g, a, b]) => {
            let base = a * x + b;
            if base <= 0.0 {
                0.0
            } else {
                base.powf(*g)
            }
        }
        (2, [g, a, b, c]) => {
            let base = a * x + b;
            if base <= 0.0 {
                *c
            } else {
                base.powf(*g) + c
            }
        }
        (3, [g, a, b, c, d]) => {
            if x >= *d {
                (a * x + b).max(0.0).powf(*g) + c
            } else {
                c * x
            }
        }
        (4, [g, a, b, c, d, e, f]) => {
            if x >= *d {
                (a * x + b).max(0.0).powf(*g) + c
            } else {
                e * x + f
            }
        }
        _ => x,
    }
}

#[derive(Debug, Clone)]
enum Transform {
    Matrix {
        matrix: [[f64; 3]; 3],
        curves: [ToneCurve; 3],
    },
    Lut8(Box<Lut8>),
    Lut16(Box<Lut16>),
    Gray(ToneCurve),
}

#[derive(Debug, Clone)]
struct Lut8 {
    input: [[u8; 256]; 3],
    matrix: [[f64; 3]; 3],
    clut: Vec<[u8; 3]>,
    grid: usize,
    output: [[u8; 256]; 3],
}

#[derive(Debug, Clone)]
struct Lut16 {
    input: [Vec<u16>; 3],
    matrix: [[f64; 3]; 3],
    clut: Vec<[u16; 3]>,
    grid: usize,
    output: [Vec<u16>; 3],
}

/// An RGB or grayscale ICC transform (matrix/TRC, `mft1`, `mft2` or gray).
///
/// # Usage
///
/// [`Self::from_profile`] decodes the bytes of a profile (the value of
/// `ICC Profile (0028,2000)`), and [`Self::from_dataset`] returns `None` when
/// the dataset carries none. [`Self::apply`] transforms one sRGB pixel and
/// [`Self::apply_to`] rewrites a whole rendered image; [`IccSink`] wraps another
/// sink for a streaming render, and
/// [`DicomImage::render_with_icc`](crate::render::DicomImage::render_with_icc)
/// runs that flow for the current frame.
#[derive(Debug, Clone)]
pub struct IccTransform {
    transform: Transform,
}

impl IccTransform {
    /// Parses an RGB matrix/TRC or LUT (`mft1`/`mft2`) profile, or a gray
    /// profile with `kTRC`.
    pub fn from_profile(profile: &[u8]) -> Result<Self, Error> {
        if profile.len() < 132 {
            return Err(Error::other("the ICC profile is shorter than its header"));
        }
        let count = read_u32(profile, 128)? as usize;
        let table_end = 132usize
            .checked_add(count * 12)
            .ok_or_else(|| Error::other("the ICC tag table overflows"))?;
        if table_end > profile.len() {
            return Err(Error::other("the ICC tag table is truncated"));
        }
        if &profile[20..24] != b"XYZ " {
            return Err(Error::other("only XYZ PCS ICC profiles are supported"));
        }
        let mut xyz = [None; 3];
        let mut curves: [Option<ToneCurve>; 3] = [None, None, None];
        let mut gray_curve = None;
        let mut lut_data = None;
        for index in 0..count {
            let entry = 132 + index * 12;
            let signature = &profile[entry..entry + 4];
            let offset = read_u32(profile, entry + 4)? as usize;
            let size = read_u32(profile, entry + 8)? as usize;
            let end = offset
                .checked_add(size)
                .ok_or_else(|| Error::other("an ICC tag overflows"))?;
            if end > profile.len() {
                return Err(Error::other("an ICC tag is outside the profile"));
            }
            let data = &profile[offset..end];
            let channel = match signature {
                b"rXYZ" => Some(0),
                b"gXYZ" => Some(1),
                b"bXYZ" => Some(2),
                _ => None,
            };
            if let Some(channel) = channel {
                xyz[channel] = Some(parse_xyz(data)?);
            }
            let channel = match signature {
                b"rTRC" => Some(0),
                b"gTRC" => Some(1),
                b"bTRC" => Some(2),
                _ => None,
            };
            if let Some(channel) = channel {
                curves[channel] = Some(parse_curve(data)?);
            }
            match signature {
                b"kTRC" => gray_curve = Some(parse_curve(data)?),
                b"A2B0" => lut_data = Some(data),
                _ => {}
            }
        }
        if let Some(data) = lut_data {
            let tag_type = data.get(..4).unwrap_or_default();
            let transform = match tag_type {
                b"mft1" => Transform::Lut8(Box::new(parse_lut8(data)?)),
                b"mft2" => Transform::Lut16(Box::new(parse_lut16(data)?)),
                _ => {
                    return Err(Error::other(
                        "only mft1/mft2 A2B0 LUT profiles are supported",
                    ))
                }
            };
            return Ok(IccTransform { transform });
        }
        let [Some(red), Some(green), Some(blue)] = xyz else {
            if let Some(curve) = gray_curve {
                return Ok(IccTransform {
                    transform: Transform::Gray(curve),
                });
            }
            return Err(Error::other(
                "the ICC profile has neither rXYZ/gXYZ/bXYZ nor A2B0 nor kTRC",
            ));
        };
        let [Some(red_curve), Some(green_curve), Some(blue_curve)] = curves else {
            return Err(Error::other("the ICC profile has no rTRC/gTRC/bTRC"));
        };
        Ok(IccTransform {
            transform: Transform::Matrix {
                matrix: [
                    [red[0], green[0], blue[0]],
                    [red[1], green[1], blue[1]],
                    [red[2], green[2], blue[2]],
                ],
                curves: [red_curve, green_curve, blue_curve],
            },
        })
    }

    /// Reads `ICC Profile (0028,2000)` from `dataset`; `Ok(None)` when absent.
    ///
    /// An unreadable profile buffer and a malformed profile are both errors.
    pub fn from_dataset(dataset: &Dataset) -> Result<Option<Self>, Error> {
        let Ok(element) = dataset.get_element(Tag::ICC_PROFILE) else {
            return Ok(None);
        };
        let buffer = element.encoded();
        let bytes = buffer.data()?;
        Self::from_profile(&bytes).map(Some)
    }

    /// Transforms one 8-bit RGB pixel.
    pub fn apply(&self, rgb: [u8; 3]) -> [u8; 3] {
        let device = [
            f64::from(rgb[0]) / 255.0,
            f64::from(rgb[1]) / 255.0,
            f64::from(rgb[2]) / 255.0,
        ];
        let pcs = match &self.transform {
            Transform::Matrix { matrix, curves } => multiply(
                matrix,
                [
                    curves[0].decode(device[0]),
                    curves[1].decode(device[1]),
                    curves[2].decode(device[2]),
                ],
            ),
            Transform::Lut8(lut) => lut.apply(device),
            Transform::Lut16(lut) => lut.apply(device),
            Transform::Gray(curve) => {
                let luminance = curve.decode(device[0]);
                [0.964_2 * luminance, luminance, 0.824_9 * luminance]
            }
        };
        Self::finish(pcs)
    }

    fn finish(pcs: [f64; 3]) -> [u8; 3] {
        let d65 = multiply(&D50_TO_D65, pcs);
        let srgb = multiply(&XYZ_TO_SRGB, d65);
        [
            encode_srgb(srgb[0]),
            encode_srgb(srgb[1]),
            encode_srgb(srgb[2]),
        ]
    }

    /// Applies the transform to every pixel of a BGRA image.
    pub fn apply_to(&self, image: &mut RawImage) {
        for pixel in image.as_bytes_mut().as_chunks_mut::<4>().0 {
            let [red, green, blue] = self.apply([pixel[2], pixel[1], pixel[0]]);
            pixel[0] = blue;
            pixel[1] = green;
            pixel[2] = red;
        }
    }
}

impl Lut8 {
    fn apply(&self, device: [f64; 3]) -> [f64; 3] {
        let mut values = [0.0; 3];
        for channel in 0..3 {
            let index = (device[channel].clamp(0.0, 1.0) * 255.0).round() as usize;
            values[channel] = f64::from(self.input[channel][index]) / 255.0;
        }
        values = multiply(&self.matrix, values);
        let grid = self.grid;
        let sampled = clut_sample(grid, values, |red, green, blue| {
            let entry = self.clut[red * grid * grid + green * grid + blue];
            [
                f64::from(entry[0]) / 255.0,
                f64::from(entry[1]) / 255.0,
                f64::from(entry[2]) / 255.0,
            ]
        });
        let mut out = [0.0; 3];
        for channel in 0..3 {
            let index = (sampled[channel].clamp(0.0, 1.0) * 255.0).round() as usize;
            out[channel] = f64::from(self.output[channel][index]) / 255.0;
        }
        out
    }
}

impl Lut16 {
    fn apply(&self, device: [f64; 3]) -> [f64; 3] {
        let mut values = [0.0; 3];
        for channel in 0..3 {
            values[channel] = table_u16(&self.input[channel], device[channel]);
        }
        values = multiply(&self.matrix, values);
        let grid = self.grid;
        let sampled = clut_sample(grid, values, |red, green, blue| {
            let entry = self.clut[red * grid * grid + green * grid + blue];
            [
                f64::from(entry[0]) / 65535.0,
                f64::from(entry[1]) / 65535.0,
                f64::from(entry[2]) / 65535.0,
            ]
        });
        let mut out = [0.0; 3];
        for channel in 0..3 {
            out[channel] = table_u16(&self.output[channel], sampled[channel]);
        }
        out
    }
}

fn table_u16(table: &[u16], value: f64) -> f64 {
    if table.is_empty() {
        return value.clamp(0.0, 1.0);
    }
    let position = value.clamp(0.0, 1.0) * (table.len() - 1) as f64;
    let low = position.floor() as usize;
    let high = (low + 1).min(table.len() - 1);
    let fraction = position - low as f64;
    let low_value = f64::from(table[low]) / 65535.0;
    let high_value = f64::from(table[high]) / 65535.0;
    low_value + (high_value - low_value) * fraction
}

/// Trilinear CLUT lookup for three inputs; `sample` maps grid indices.
fn clut_sample<F>(grid: usize, values: [f64; 3], sample: F) -> [f64; 3]
where
    F: Fn(usize, usize, usize) -> [f64; 3],
{
    let position = values.map(|value| value.clamp(0.0, 1.0) * (grid - 1) as f64);
    let low = position.map(|value| value.floor() as usize);
    let high = low.map(|value| (value + 1).min(grid - 1));
    let fraction = [
        position[0] - low[0] as f64,
        position[1] - low[1] as f64,
        position[2] - low[2] as f64,
    ];
    let mut result = [0.0; 3];
    for corner in 0..8 {
        let red = if corner & 1 == 0 { low[0] } else { high[0] };
        let green = if corner & 2 == 0 { low[1] } else { high[1] };
        let blue = if corner & 4 == 0 { low[2] } else { high[2] };
        let weight = (if corner & 1 == 0 {
            1.0 - fraction[0]
        } else {
            fraction[0]
        }) * (if corner & 2 == 0 {
            1.0 - fraction[1]
        } else {
            fraction[1]
        }) * (if corner & 4 == 0 {
            1.0 - fraction[2]
        } else {
            fraction[2]
        });
        let value = sample(red, green, blue);
        result[0] += value[0] * weight;
        result[1] += value[1] * weight;
        result[2] += value[2] * weight;
    }
    result
}

fn parse_matrix(data: &[u8]) -> [[f64; 3]; 3] {
    let mut matrix = [[0.0; 3]; 3];
    for (index, cell) in matrix.iter_mut().flatten().enumerate() {
        *cell = read_s15fixed16(data, 12 + index * 4).unwrap_or(0.0);
    }
    matrix
}

fn parse_lut8(data: &[u8]) -> Result<Lut8, Error> {
    if data.len() < 48 {
        return Err(Error::other("an mft1 tag is truncated"));
    }
    if data[8] != 3 || data[9] != 3 {
        return Err(Error::other("only 3-to-3 mft1 profiles are supported"));
    }
    let grid = usize::from(data[10]);
    if grid < 2 {
        return Err(Error::other("an mft1 CLUT needs at least a 2-point grid"));
    }
    let matrix = parse_matrix(data);
    let input_start = 48;
    let clut_start = input_start + 3 * 256;
    let clut_len = grid * grid * grid;
    let output_start = clut_start + clut_len * 3;
    if data.len() < output_start + 3 * 256 {
        return Err(Error::other("an mft1 tag is truncated"));
    }
    let mut input = [[0u8; 256]; 3];
    for channel in 0..3 {
        input[channel]
            .copy_from_slice(&data[input_start + channel * 256..input_start + (channel + 1) * 256]);
    }
    let clut = data[clut_start..output_start]
        .as_chunks::<3>()
        .0
        .iter()
        .map(|entry| [entry[0], entry[1], entry[2]])
        .collect();
    let mut output = [[0u8; 256]; 3];
    for channel in 0..3 {
        output[channel].copy_from_slice(
            &data[output_start + channel * 256..output_start + (channel + 1) * 256],
        );
    }
    Ok(Lut8 {
        input,
        matrix,
        clut,
        grid,
        output,
    })
}

fn parse_lut16(data: &[u8]) -> Result<Lut16, Error> {
    if data.len() < 52 {
        return Err(Error::other("an mft2 tag is truncated"));
    }
    if data[8] != 3 || data[9] != 3 {
        return Err(Error::other("only 3-to-3 mft2 profiles are supported"));
    }
    let grid = usize::from(data[10]);
    let input_entries = usize::from(u16::from_be_bytes([data[48], data[49]]));
    let output_entries = usize::from(u16::from_be_bytes([data[50], data[51]]));
    if grid < 2 || input_entries < 2 || output_entries < 2 {
        return Err(Error::other(
            "an mft2 CLUT/table needs at least two entries",
        ));
    }
    let matrix = parse_matrix(data);
    let input_start = 52;
    let clut_start = input_start + 3 * input_entries * 2;
    let clut_len = grid * grid * grid;
    let output_start = clut_start + clut_len * 3 * 2;
    if data.len() < output_start + 3 * output_entries * 2 {
        return Err(Error::other("an mft2 tag is truncated"));
    }
    let mut input: [Vec<u16>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for (channel, table) in input.iter_mut().enumerate() {
        let start = input_start + channel * input_entries * 2;
        *table = (0..input_entries)
            .map(|index| u16::from_be_bytes([data[start + index * 2], data[start + index * 2 + 1]]))
            .collect();
    }
    let clut = data[clut_start..output_start]
        .as_chunks::<6>()
        .0
        .iter()
        .map(|entry| {
            [
                u16::from_be_bytes([entry[0], entry[1]]),
                u16::from_be_bytes([entry[2], entry[3]]),
                u16::from_be_bytes([entry[4], entry[5]]),
            ]
        })
        .collect();
    let mut output: [Vec<u16>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for (channel, table) in output.iter_mut().enumerate() {
        let start = output_start + channel * output_entries * 2;
        *table = (0..output_entries)
            .map(|index| u16::from_be_bytes([data[start + index * 2], data[start + index * 2 + 1]]))
            .collect();
    }
    Ok(Lut16 {
        input,
        matrix,
        clut,
        grid,
        output,
    })
}

/// Wraps an [`ImageSink`] and applies the transform to BGRA rows before they
/// reach the inner sink (streaming colour management).
#[derive(Debug, Clone)]
pub struct IccSink<S> {
    transform: IccTransform,
    sink: S,
    line: Vec<u8>,
}

impl<S> IccSink<S> {
    /// Wraps `sink` with `transform`.
    pub fn new(transform: IccTransform, sink: S) -> Self {
        IccSink {
            transform,
            sink,
            line: Vec::new(),
        }
    }

    /// Returns the wrapped sink when the render is finished.
    pub fn into_inner(self) -> S {
        self.sink
    }
}

impl<S: ImageSink> ImageSink for IccSink<S> {
    fn preferred_format(&self) -> RowFormat {
        self.sink.preferred_format()
    }

    fn begin(&mut self, info: &ImageInfo, layout: ImageLayout) -> Result<(), Error> {
        if layout.format == RowFormat::Bgra8 {
            self.line.clear();
            self.line.resize(layout.width as usize * 4, 0);
        }
        self.sink.begin(info, layout)
    }

    fn row(&mut self, y: u32, row: &[u8]) -> Result<(), Error> {
        if self.sink.preferred_format() != RowFormat::Bgra8 {
            // 16-bit/float rows are display-range expansions; leave them alone.
            return self.sink.row(y, row);
        }
        if self.line.len() != row.len() {
            self.line.resize(row.len(), 0);
        }
        for (target, source) in self
            .line
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(row.as_chunks::<4>().0)
        {
            let [red, green, blue] = self.transform.apply([source[2], source[1], source[0]]);
            target[0] = blue;
            target[1] = green;
            target[2] = red;
            target[3] = source[3];
        }
        self.sink.row(y, &self.line)
    }

    fn end(&mut self) -> Result<(), Error> {
        self.sink.end()
    }
}

fn parse_xyz(data: &[u8]) -> Result<[f64; 3], Error> {
    if data.len() < 20 || &data[..4] != b"XYZ " {
        return Err(Error::other("an ICC XYZ tag is malformed"));
    }
    Ok([
        read_s15fixed16(data, 8)?,
        read_s15fixed16(data, 12)?,
        read_s15fixed16(data, 16)?,
    ])
}

fn parse_curve(data: &[u8]) -> Result<ToneCurve, Error> {
    if data.len() < 12 {
        return Err(Error::other("an ICC tone curve is truncated"));
    }
    if &data[..4] == b"para" {
        let kind = u16::from_be_bytes([data[8], data[9]]);
        let count = match kind {
            0 => 1,
            1 => 3,
            2 => 4,
            3 => 5,
            4 => 7,
            _ => return Err(Error::other("an ICC parametric curve has an unknown type")),
        };
        if data.len() < 12 + count * 4 {
            return Err(Error::other("an ICC parametric curve is truncated"));
        }
        let params = (0..count)
            .map(|index| read_s15fixed16(data, 12 + index * 4))
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(ToneCurve::Parametric(kind, params));
    }
    if &data[..4] != b"curv" {
        return Err(Error::other("an ICC tone curve has an unknown type"));
    }
    let count = read_u32(data, 8)? as usize;
    if count == 0 {
        return Ok(ToneCurve::Identity);
    }
    if data.len() < 12 + count * 2 {
        return Err(Error::other("an ICC tone curve is truncated"));
    }
    if count == 1 {
        let gamma = f64::from(u16::from_be_bytes([data[12], data[13]])) / 256.0;
        if gamma <= 0.0 {
            return Err(Error::other("an ICC tone curve has a zero gamma"));
        }
        return Ok(ToneCurve::Gamma(gamma));
    }
    let table = (0..count)
        .map(|index| u16::from_be_bytes([data[12 + index * 2], data[13 + index * 2]]))
        .collect();
    Ok(ToneCurve::Table(table))
}

fn read_u32(data: &[u8], offset: usize) -> Result<u32, Error> {
    let bytes = data
        .get(offset..offset + 4)
        .ok_or_else(|| Error::other("an ICC field is truncated"))?;
    Ok(u32::from_be_bytes(bytes.try_into().expect("four bytes")))
}

fn read_s15fixed16(data: &[u8], offset: usize) -> Result<f64, Error> {
    let value = read_u32(data, offset)? as i32;
    Ok(f64::from(value) / 65536.0)
}

fn multiply(matrix: &[[f64; 3]; 3], vector: [f64; 3]) -> [f64; 3] {
    [
        matrix[0][0] * vector[0] + matrix[0][1] * vector[1] + matrix[0][2] * vector[2],
        matrix[1][0] * vector[0] + matrix[1][1] * vector[1] + matrix[1][2] * vector[2],
        matrix[2][0] * vector[0] + matrix[2][1] * vector[1] + matrix[2][2] * vector[2],
    ]
}

fn encode_srgb(value: f64) -> u8 {
    let value = value.clamp(0.0, 1.0);
    let encoded = if value <= 0.003_130_8 {
        12.92 * value
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    };
    (encoded * 255.0).round().clamp(0.0, 255.0) as u8
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn fixed(value: f64) -> [u8; 4] {
        ((value * 65536.0).round() as i32).to_be_bytes()
    }

    fn curve(gamma: f64) -> Vec<u8> {
        let mut tag = b"curv".to_vec();
        tag.extend([0u8; 4]);
        tag.extend(1u32.to_be_bytes());
        tag.extend(((gamma * 256.0).round() as u16).to_be_bytes());
        tag
    }

    pub(crate) fn s_rgb_profile() -> Vec<u8> {
        let matrix = [
            [0.436_074_7, 0.385_064_9, 0.143_080_4],
            [0.222_504_5, 0.716_878_6, 0.060_616_9],
            [0.013_932_2, 0.097_104_5, 0.714_173_3],
        ];
        let mut profile = base_profile();
        let tags: Vec<(&[u8; 4], Vec<u8>)> = vec![
            (b"rXYZ", xyz_tag(matrix[0][0], matrix[1][0], matrix[2][0])),
            (b"gXYZ", xyz_tag(matrix[0][1], matrix[1][1], matrix[2][1])),
            (b"bXYZ", xyz_tag(matrix[0][2], matrix[1][2], matrix[2][2])),
            (b"rTRC", curve(2.2)),
            (b"gTRC", curve(2.2)),
            (b"bTRC", curve(2.2)),
        ];
        profile.extend((tags.len() as u32).to_be_bytes());
        let mut offset = 132 + tags.len() * 12;
        let mut body = Vec::new();
        for (signature, data) in &tags {
            profile.extend(*signature);
            profile.extend((offset as u32).to_be_bytes());
            profile.extend((data.len() as u32).to_be_bytes());
            offset += data.len();
            body.extend_from_slice(data);
        }
        profile.extend(body);
        profile
    }

    fn base_profile() -> Vec<u8> {
        let mut profile = vec![0u8; 128];
        profile[20..24].copy_from_slice(b"XYZ ");
        profile
    }

    const SRGB_TO_D50: [[f64; 3]; 3] = [
        [0.436_074_7, 0.385_064_9, 0.143_080_4],
        [0.222_504_5, 0.716_878_6, 0.060_616_9],
        [0.013_932_2, 0.097_104_5, 0.714_173_3],
    ];

    fn matrix_bytes(tag: &mut Vec<u8>) {
        for row in SRGB_TO_D50 {
            for value in row {
                tag.extend(fixed(value));
            }
        }
    }

    fn mft1_tag() -> Vec<u8> {
        let mut tag = b"mft1".to_vec();
        tag.extend([0u8; 4]);
        tag.extend([3u8, 3, 2, 0]);
        matrix_bytes(&mut tag);
        for _ in 0..3 {
            tag.extend((0..=255u8).collect::<Vec<_>>());
        }
        for red in 0..2u8 {
            for green in 0..2u8 {
                for blue in 0..2u8 {
                    tag.extend([red * 255, green * 255, blue * 255]);
                }
            }
        }
        for _ in 0..3 {
            tag.extend((0..=255u8).collect::<Vec<_>>());
        }
        tag
    }

    fn mft2_tag() -> Vec<u8> {
        let mut tag = b"mft2".to_vec();
        tag.extend([0u8; 4]);
        tag.extend([3u8, 3, 2, 0]);
        matrix_bytes(&mut tag);
        tag.extend(2u16.to_be_bytes());
        tag.extend(2u16.to_be_bytes());
        for _ in 0..3 {
            tag.extend(0u16.to_be_bytes());
            tag.extend(65535u16.to_be_bytes());
        }
        for red in 0..2u16 {
            for green in 0..2u16 {
                for blue in 0..2u16 {
                    tag.extend((red * 65535).to_be_bytes());
                    tag.extend((green * 65535).to_be_bytes());
                    tag.extend((blue * 65535).to_be_bytes());
                }
            }
        }
        for _ in 0..3 {
            tag.extend(0u16.to_be_bytes());
            tag.extend(65535u16.to_be_bytes());
        }
        tag
    }

    fn lut_profile(tag: Vec<u8>) -> Vec<u8> {
        let mut profile = base_profile();
        profile.extend(1u32.to_be_bytes());
        profile.extend(b"A2B0");
        profile.extend((144u32).to_be_bytes());
        profile.extend((tag.len() as u32).to_be_bytes());
        profile.extend(tag);
        profile
    }

    fn xyz_tag(x: f64, y: f64, z: f64) -> Vec<u8> {
        let mut tag = b"XYZ ".to_vec();
        tag.extend([0u8; 4]);
        tag.extend(fixed(x));
        tag.extend(fixed(y));
        tag.extend(fixed(z));
        tag
    }

    #[test]
    fn a_matrix_trc_profile_transforms_rgb() {
        let profile = IccTransform::from_profile(&s_rgb_profile()).unwrap();
        assert_eq!(profile.apply([0, 0, 0]), [0, 0, 0]);
        let white = profile.apply([255, 255, 255]);
        assert!(
            white.iter().all(|&channel| channel >= 250),
            "white stays white, got {white:?}"
        );
        let red = profile.apply([255, 0, 0]);
        assert!(red[0] >= 250, "red keeps its red channel, got {red:?}");
        assert!(
            red[1] <= 5 && red[2] <= 5,
            "red has no green/blue, got {red:?}"
        );
    }

    #[test]
    fn a_table_tone_curve_interpolates() {
        let mut tag = b"curv".to_vec();
        tag.extend([0u8; 4]);
        tag.extend(3u32.to_be_bytes());
        tag.extend([0u16, 32768, 65535].map(u16::to_be_bytes).concat());
        let curve = parse_curve(&tag).unwrap();
        assert!((curve.decode(0.5) - 0.5).abs() < 1e-4);
        assert!(curve.decode(0.25) < 0.3);
    }

    #[test]
    fn malformed_profiles_are_rejected() {
        assert!(IccTransform::from_profile(&[0u8; 8]).is_err());
        let mut profile = s_rgb_profile();
        profile.truncate(140);
        assert!(IccTransform::from_profile(&profile).is_err());
    }

    #[test]
    fn mft1_and_mft2_lut_profiles_transform_red() {
        for tag in [mft1_tag(), mft2_tag()] {
            let transform = IccTransform::from_profile(&lut_profile(tag)).unwrap();
            let red = transform.apply([255, 0, 0]);
            assert!(red[0] >= 250, "red keeps its channel, got {red:?}");
            assert!(red[1] <= 12 && red[2] <= 12, "no green/blue, got {red:?}");
        }
    }

    #[test]
    fn parametric_curves_decode() {
        let gamma = parse_curve(&{
            let mut tag = b"para".to_vec();
            tag.extend([0u8; 4]);
            tag.extend(0u16.to_be_bytes());
            tag.extend(0u16.to_be_bytes());
            tag.extend(fixed(2.0));
            tag
        })
        .unwrap();
        assert!((gamma.decode(0.5) - 0.25).abs() < 1e-3);

        let s_curve = parse_curve(&{
            let mut tag = b"para".to_vec();
            tag.extend([0u8; 4]);
            tag.extend(4u16.to_be_bytes());
            tag.extend(0u16.to_be_bytes());
            tag.extend(fixed(1.0));
            tag.extend(fixed(1.0));
            tag.extend(fixed(0.0));
            tag.extend(fixed(0.0));
            tag.extend(fixed(0.5));
            tag.extend(fixed(1.0));
            tag.extend(fixed(0.0));
            tag
        })
        .unwrap();
        assert!((s_curve.decode(0.25) - 0.25).abs() < 1e-3);
        let upper = s_curve.decode(0.75);
        assert!((upper - 0.75).abs() < 1e-3, "upper branch is {upper}");
    }

    #[test]
    fn gray_profiles_use_ktrc() {
        let mut profile = base_profile();
        profile.extend(1u32.to_be_bytes());
        profile.extend(b"kTRC");
        profile.extend((144u32).to_be_bytes());
        let mut tag = b"curv".to_vec();
        tag.extend([0u8; 4]);
        tag.extend(1u32.to_be_bytes());
        tag.extend(((1.0 * 256.0) as u16).to_be_bytes());
        profile.extend((tag.len() as u32).to_be_bytes());
        profile.extend(tag);
        let transform = IccTransform::from_profile(&profile).unwrap();
        let gray = transform.apply([128, 128, 128]);
        assert!(
            gray[0].abs_diff(gray[1]) <= 1 && gray[1].abs_diff(gray[2]) <= 1,
            "a neutral gray stays neutral, got {gray:?}"
        );
    }

    #[test]
    fn the_embedded_profile_is_read_from_a_dataset() {
        let mut dataset = Dataset::new();
        let bytes: crate::model::buffer::SharedBuffer =
            std::sync::Arc::new(crate::model::buffer::MemoryBuffer::from(s_rgb_profile()));
        dataset.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::ICC_PROFILE,
                crate::model::vr::Vr::Ob,
                bytes,
            ),
        ));
        assert!(IccTransform::from_dataset(&dataset).unwrap().is_some());
    }

    #[test]
    fn an_unreadable_embedded_profile_is_an_error() {
        #[derive(Debug)]
        struct UnreadableBuffer;
        impl crate::model::buffer::ByteBuffer for UnreadableBuffer {
            fn size(&self) -> u64 {
                1
            }
            fn is_memory(&self) -> bool {
                false
            }
            fn data(&self) -> std::io::Result<std::borrow::Cow<'_, [u8]>> {
                Err(std::io::Error::other("the profile could not be read"))
            }
        }

        let mut dataset = Dataset::new();
        let bytes: crate::model::buffer::SharedBuffer = std::sync::Arc::new(UnreadableBuffer);
        dataset.insert_or_update(crate::model::item::DicomItem::Element(
            crate::model::element::DicomElement::new_bytes(
                Tag::ICC_PROFILE,
                crate::model::vr::Vr::Ob,
                bytes,
            ),
        ));
        assert!(IccTransform::from_dataset(&dataset).is_err());
    }

    #[test]
    fn an_icc_sink_transforms_streamed_rows() {
        #[derive(Default)]
        struct Recorder {
            rows: Vec<Vec<u8>>,
        }
        impl ImageSink for Recorder {
            fn begin(&mut self, _info: &ImageInfo, _layout: ImageLayout) -> Result<(), Error> {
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

        let transform = IccTransform::from_profile(&s_rgb_profile()).unwrap();
        let expected = transform.apply([255, 0, 0]);
        let mut sink = IccSink::new(transform, Recorder::default());
        sink.row(0, &[0, 0, 255, 255]).unwrap();
        let rows = sink.into_inner().rows;
        assert_eq!(rows, vec![vec![expected[2], expected[1], expected[0], 255]]);
    }
}
