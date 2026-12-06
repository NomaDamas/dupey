use std::collections::HashMap;
use std::path::{Path, PathBuf};

use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageReader};
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use zenpixels::{AlphaMode, PixelFormat};

use crate::error::{Error, Result};
use crate::family::{Family, FamilyEdge, FamilyMember, Relation, UnionFind};

pub const DEFAULT_IMAGE_THRESHOLD: f64 = 0.90;
pub const IMAGE_HASH_BITS: u32 = 128;

const DCT_SIDE: usize = 32;
const DCT_KEEP: usize = 8;
const GRAD_COLS: usize = 9;
const GRAD_ROWS: usize = 8;
const FLAT_STDDEV: f64 = 1.5;
const TRANSIENT_BYTES_PER_PIXEL: u64 = 8;
const MAX_DECODED_BYTES: u64 = 1 << 30;
const AVIF_TRANSIENT_BYTES_PER_PIXEL: u64 = 12;
const EXACT_DOMAIN: &[u8] = b"dupey-image-v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PerceptualHash(pub u128);

impl PerceptualHash {
    pub fn distance(self, other: Self) -> u32 {
        (self.0 ^ other.0).count_ones()
    }

    pub fn similarity(self, other: Self) -> f64 {
        1.0 - f64::from(self.distance(other)) / f64::from(IMAGE_HASH_BITS)
    }

    pub fn to_hex(self) -> String {
        format!("{:032x}", self.0)
    }

    pub fn from_hex(s: &str) -> Option<Self> {
        if s.len() != 32 {
            return None;
        }
        u128::from_str_radix(s, 16).ok().map(Self)
    }
}

impl serde::Serialize for PerceptualHash {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

#[derive(Debug, Clone)]
pub struct ImageFingerprint {
    pub width: u32,
    pub height: u32,
    pub exact_hash: String,
    pub hash: Option<PerceptualHash>,
}

fn reader(path: &Path) -> Result<ImageReader<std::io::BufReader<std::fs::File>>> {
    let io = |source| Error::Io {
        path: path.to_path_buf(),
        source,
    };
    ImageReader::open(path)
        .map_err(io)?
        .with_guessed_format()
        .map_err(io)
}

fn decode_error(path: &Path, e: image::ImageError) -> Error {
    Error::Extract {
        path: path.to_path_buf(),
        message: e.to_string(),
    }
}

pub fn decode_cost(path: &Path) -> u64 {
    if is_avif(path) {
        return avif_probe(path)
            .map(|info| {
                u64::from(info.width) * u64::from(info.height) * AVIF_TRANSIENT_BYTES_PER_PIXEL
            })
            .unwrap_or(0);
    }
    reader(path)
        .and_then(|r| r.into_dimensions().map_err(|e| decode_error(path, e)))
        .map(|(w, h)| u64::from(w) * u64::from(h) * TRANSIENT_BYTES_PER_PIXEL)
        .unwrap_or(0)
}

pub fn max_distance(threshold: f64) -> u32 {
    ((1.0 - threshold) * f64::from(IMAGE_HASH_BITS) + 1e-9)
        .floor()
        .clamp(0.0, f64::from(IMAGE_HASH_BITS - 1)) as u32
}

pub fn fingerprint(path: &Path) -> Result<ImageFingerprint> {
    let img = if is_avif(path) {
        decode_avif_guarded(path, MAX_DECODED_BYTES)?
    } else {
        decode_raster(path)?
    };
    Ok(fingerprint_pixels(&img))
}

fn decode_raster(path: &Path) -> Result<DynamicImage> {
    let mut decoder = reader(path)?
        .into_decoder()
        .map_err(|e| decode_error(path, e))?;
    let declared = decoder.total_bytes();
    if declared > MAX_DECODED_BYTES {
        return Err(too_large(path, declared, MAX_DECODED_BYTES));
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder).map_err(|e| decode_error(path, e))?;
    if orientation != Orientation::NoTransforms {
        img.apply_orientation(orientation);
    }
    Ok(img)
}

fn too_large(path: &Path, declared: u64, limit: u64) -> Error {
    Error::Extract {
        path: path.to_path_buf(),
        message: format!("image too large to decode: {declared} bytes of pixels, limit {limit}"),
    }
}

fn is_avif(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 64];
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let n = file.read(&mut head).unwrap_or(0);
    if n < 16 || &head[4..8] != b"ftyp" {
        return false;
    }
    let size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
    let end = size.clamp(16, n);
    let major = &head[8..12];
    let compatible = head[16..end].chunks_exact(4);
    std::iter::once(major)
        .chain(compatible)
        .any(|b| b == b"avif" || b == b"avis")
}

fn avif_message(e: &dyn std::fmt::Display) -> String {
    let text = e.to_string();
    format!(
        "avif: {}",
        text.lines().next().unwrap_or("decode error").trim()
    )
}

fn avif_decoder(path: &Path, data: &[u8], max_bytes: u64) -> Result<zenavif::ManagedAvifDecoder> {
    let avif_error = |e: &dyn std::fmt::Display| Error::Extract {
        path: path.to_path_buf(),
        message: avif_message(e),
    };
    let max_pixels = u32::try_from(max_bytes / 3 * 2).unwrap_or(u32::MAX);
    let config = zenavif::DecoderConfig::new()
        .threads(1)
        .frame_size_limit(max_pixels);
    zenavif::ManagedAvifDecoder::new(data, &config).map_err(|e| avif_error(&e))
}

fn avif_probe(path: &Path) -> Result<zenavif::ImageInfo> {
    let data = std::fs::read(path).map_err(|source| Error::Io {
        path: path.to_path_buf(),
        source,
    })?;
    avif_decoder(path, &data, MAX_DECODED_BYTES)?
        .probe_info()
        .map_err(|e| Error::Extract {
            path: path.to_path_buf(),
            message: avif_message(&e),
        })
}

/// Stack for the AV1 decoder. Its frame and tile state lives on the stack and
/// overflows a 256 KiB caller; Windows' 1 MiB main thread overflows on real
/// photos. A dedicated thread makes the result independent of the caller.
const AVIF_DECODE_STACK_BYTES: usize = 64 << 20;

fn decode_avif_guarded(path: &Path, max_bytes: u64) -> Result<DynamicImage> {
    let crashed = || Error::Extract {
        path: path.to_path_buf(),
        message: "avif: decoder crashed on this file".into(),
    };
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(AVIF_DECODE_STACK_BYTES)
            .spawn_scoped(scope, || decode_avif(path, max_bytes))
            .map_err(|e| Error::Io {
                path: path.to_path_buf(),
                source: e,
            })?
            .join()
            .unwrap_or_else(|_| Err(crashed()))
    })
}

fn decode_avif(path: &Path, max_bytes: u64) -> Result<DynamicImage> {
    let err = |message: String| Error::Extract {
        path: path.to_path_buf(),
        message,
    };
    let data = std::fs::read(path).map_err(|source| Error::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut decoder = avif_decoder(path, &data, max_bytes)?;
    let info = decoder.probe_info().map_err(|e| err(avif_message(&e)))?;
    let channels = if info.has_alpha { 4 } else { 3 };
    let sample = if info.bit_depth > 8 { 2 } else { 1 };
    let declared = u64::from(info.width) * u64::from(info.height) * channels * sample;
    if declared > max_bytes {
        return Err(too_large(path, declared, max_bytes));
    }
    let (pixels, info) = decoder
        .decode_full(&zenavif::Unstoppable)
        .map_err(|e| err(avif_message(&e)))?;
    drop(data);
    // zenavif converts an identity matrix (lossless RGB stored as GBR
    // planes) as if it were BT.601, which silently corrupts colours. A wrong
    // pixel hash is worse than no hash: refuse the file.
    if info.matrix_coefficients == zenavif::MatrixCoefficients::IDENTITY {
        return Err(err(
            "avif: lossless RGB (identity matrix) is not supported by the decoder".into(),
        ));
    }
    let mut img = avif_to_image(pixels).map_err(err)?;
    let rotation = match info.rotation.map_or(0, |r| r.angle) {
        90 => Orientation::Rotate270,
        180 => Orientation::Rotate180,
        270 => Orientation::Rotate90,
        _ => Orientation::NoTransforms,
    };
    // libheif and libavif write axis 1 for a left-right flip (EXIF 2) and
    // axis 0 for a top-bottom flip; heif-dec agrees on the fixtures.
    let mirror = match info.mirror.map(|m| m.axis) {
        Some(0) => Orientation::FlipVertical,
        Some(_) => Orientation::FlipHorizontal,
        None => Orientation::NoTransforms,
    };
    for step in [rotation, mirror] {
        if step != Orientation::NoTransforms {
            img.apply_orientation(step);
        }
    }
    Ok(img)
}

fn avif_to_image(pixels: zenavif::PixelBuffer) -> std::result::Result<DynamicImage, String> {
    let (w, h) = (pixels.width(), pixels.height());
    let descriptor = pixels.descriptor();
    debug_assert!(descriptor.alpha != Some(AlphaMode::Premultiplied));
    let format = descriptor.format;
    let row_bytes = w as usize * format.bytes_per_pixel();
    let stride = pixels.stride();
    let mut bytes = if stride == row_bytes {
        pixels.into_vec()
    } else {
        let slice = pixels.as_slice();
        let mut packed = Vec::with_capacity(row_bytes * h as usize);
        for y in 0..h {
            packed.extend_from_slice(&slice.row(y)[..row_bytes]);
        }
        packed
    };
    bytes.truncate(row_bytes * h as usize);
    let u16s = |bytes: &[u8]| -> Vec<u16> {
        bytes
            .chunks_exact(2)
            .map(|b| u16::from_ne_bytes([b[0], b[1]]))
            .collect()
    };
    let bad = || format!("avif: unexpected pixel buffer for {w}x{h} {format:?}");
    Ok(match format {
        PixelFormat::Rgb8 => {
            DynamicImage::ImageRgb8(image::RgbImage::from_raw(w, h, bytes).ok_or_else(bad)?)
        }
        PixelFormat::Rgba8 => {
            DynamicImage::ImageRgba8(image::RgbaImage::from_raw(w, h, bytes).ok_or_else(bad)?)
        }
        PixelFormat::Gray8 => {
            DynamicImage::ImageLuma8(image::GrayImage::from_raw(w, h, bytes).ok_or_else(bad)?)
        }
        PixelFormat::GrayA8 => {
            DynamicImage::ImageLumaA8(image::GrayAlphaImage::from_raw(w, h, bytes).ok_or_else(bad)?)
        }
        PixelFormat::Rgb16 => DynamicImage::ImageRgb16(
            image::ImageBuffer::from_raw(w, h, u16s(&bytes)).ok_or_else(bad)?,
        ),
        PixelFormat::Rgba16 => DynamicImage::ImageRgba16(
            image::ImageBuffer::from_raw(w, h, u16s(&bytes)).ok_or_else(bad)?,
        ),
        PixelFormat::Gray16 => DynamicImage::ImageLuma16(
            image::ImageBuffer::from_raw(w, h, u16s(&bytes)).ok_or_else(bad)?,
        ),
        PixelFormat::GrayA16 => DynamicImage::ImageLumaA16(
            image::ImageBuffer::from_raw(w, h, u16s(&bytes)).ok_or_else(bad)?,
        ),
        other => return Err(format!("avif: unsupported pixel format {other:?}")),
    })
}

#[derive(Clone, Copy)]
enum Layout {
    L,
    La,
    Rgb,
    Rgba,
}

enum Samples<'a> {
    Eight(Layout, &'a [u8]),
    Sixteen(Layout, &'a [u16]),
}

impl Layout {
    fn channels(self) -> usize {
        match self {
            Self::L => 1,
            Self::La => 2,
            Self::Rgb => 3,
            Self::Rgba => 4,
        }
    }
}

fn luma(r: u8, g: u8, b: u8) -> u8 {
    ((u32::from(r) * 54 + u32::from(g) * 183 + u32::from(b) * 19) >> 8) as u8
}

fn luma16(r: u16, g: u16, b: u16) -> u16 {
    ((u32::from(r) * 54 + u32::from(g) * 183 + u32::from(b) * 19) >> 8) as u16
}

fn over_white16(c: u16, alpha: u16) -> u16 {
    let (c, a) = (u64::from(c), u64::from(alpha));
    ((c * a + 65535 * (65535 - a) + 32767) / 65535) as u16
}

fn over_white(c: u8, alpha: u8) -> u8 {
    let (c, a) = (u32::from(c), u32::from(alpha));
    ((c * a + 255 * (255 - a) + 127) / 255) as u8
}

fn fingerprint_pixels(img: &DynamicImage) -> ImageFingerprint {
    let converted;
    let samples = match img {
        DynamicImage::ImageLuma8(b) => Samples::Eight(Layout::L, b.as_raw()),
        DynamicImage::ImageLumaA8(b) => Samples::Eight(Layout::La, b.as_raw()),
        DynamicImage::ImageRgb8(b) => Samples::Eight(Layout::Rgb, b.as_raw()),
        DynamicImage::ImageRgba8(b) => Samples::Eight(Layout::Rgba, b.as_raw()),
        DynamicImage::ImageLuma16(b) => Samples::Sixteen(Layout::L, b.as_raw()),
        DynamicImage::ImageLumaA16(b) => Samples::Sixteen(Layout::La, b.as_raw()),
        DynamicImage::ImageRgb16(b) => Samples::Sixteen(Layout::Rgb, b.as_raw()),
        DynamicImage::ImageRgba16(b) => Samples::Sixteen(Layout::Rgba, b.as_raw()),
        other => {
            converted = other.to_rgba8();
            Samples::Eight(Layout::Rgba, converted.as_raw())
        }
    };
    let (w, h) = (img.width() as usize, img.height() as usize);

    let mut hasher = Sha256::new();
    hasher.update(EXACT_DOMAIN);
    hasher.update(img.width().to_le_bytes());
    hasher.update(img.height().to_le_bytes());
    let mut thumb = Grid::new(w, h, DCT_SIDE, DCT_SIDE);
    let mut grad = Grid::new(w, h, GRAD_COLS, GRAD_ROWS);
    let mut rgba = vec![0u8; w * 4];
    let mut lum = vec![0u16; w];
    let flat_stddev = match samples {
        Samples::Eight(..) => FLAT_STDDEV,
        Samples::Sixteen(..) => FLAT_STDDEV * 64.0,
    };

    for y in 0..h {
        match samples {
            Samples::Eight(layout, bytes) => {
                let stride = w * layout.channels();
                let row = &bytes[y * stride..(y + 1) * stride];
                match layout {
                    Layout::L => {
                        for (x, &l) in row.iter().enumerate() {
                            rgba[x * 4..x * 4 + 4].copy_from_slice(&[l, l, l, 255]);
                            lum[x] = u16::from(l);
                        }
                    }
                    Layout::La => {
                        for (x, px) in row.chunks_exact(2).enumerate() {
                            rgba[x * 4..x * 4 + 4].copy_from_slice(&[px[0], px[0], px[0], px[1]]);
                            lum[x] = u16::from(over_white(px[0], px[1]));
                        }
                    }
                    Layout::Rgb => {
                        for (x, px) in row.chunks_exact(3).enumerate() {
                            rgba[x * 4..x * 4 + 4].copy_from_slice(&[px[0], px[1], px[2], 255]);
                            lum[x] = u16::from(luma(px[0], px[1], px[2]));
                        }
                    }
                    Layout::Rgba => {
                        rgba.copy_from_slice(row);
                        for (x, px) in row.chunks_exact(4).enumerate() {
                            lum[x] = u16::from(if px[3] == 255 {
                                luma(px[0], px[1], px[2])
                            } else {
                                luma(
                                    over_white(px[0], px[3]),
                                    over_white(px[1], px[3]),
                                    over_white(px[2], px[3]),
                                )
                            });
                        }
                    }
                }
            }
            Samples::Sixteen(layout, words) => {
                let stride = w * layout.channels();
                let row = &words[y * stride..(y + 1) * stride];
                let hi = |v: u16| (v >> 8) as u8;
                match layout {
                    Layout::L => {
                        for (x, &l) in row.iter().enumerate() {
                            rgba[x * 4..x * 4 + 4].copy_from_slice(&[hi(l), hi(l), hi(l), 255]);
                            lum[x] = l;
                        }
                    }
                    Layout::La => {
                        for (x, px) in row.chunks_exact(2).enumerate() {
                            rgba[x * 4..x * 4 + 4].copy_from_slice(&[
                                hi(px[0]),
                                hi(px[0]),
                                hi(px[0]),
                                hi(px[1]),
                            ]);
                            lum[x] = over_white16(px[0], px[1]);
                        }
                    }
                    Layout::Rgb => {
                        for (x, px) in row.chunks_exact(3).enumerate() {
                            rgba[x * 4..x * 4 + 4].copy_from_slice(&[
                                hi(px[0]),
                                hi(px[1]),
                                hi(px[2]),
                                255,
                            ]);
                            lum[x] = luma16(px[0], px[1], px[2]);
                        }
                    }
                    Layout::Rgba => {
                        for (x, px) in row.chunks_exact(4).enumerate() {
                            rgba[x * 4..x * 4 + 4].copy_from_slice(&[
                                hi(px[0]),
                                hi(px[1]),
                                hi(px[2]),
                                hi(px[3]),
                            ]);
                            lum[x] = if px[3] == u16::MAX {
                                luma16(px[0], px[1], px[2])
                            } else {
                                luma16(
                                    over_white16(px[0], px[3]),
                                    over_white16(px[1], px[3]),
                                    over_white16(px[2], px[3]),
                                )
                            };
                        }
                    }
                }
            }
        }
        hasher.update(&rgba);
        thumb.push_row(y, &lum);
        grad.push_row(y, &lum);
    }

    let hash = dct_hash(&thumb.finish(), flat_stddev).map(|dct| {
        let gradient = gradient_hash(&grad.finish());
        PerceptualHash(u128::from(dct) << 64 | u128::from(gradient))
    });
    ImageFingerprint {
        width: img.width(),
        height: img.height(),
        exact_hash: hex::encode(hasher.finalize()),
        hash,
    }
}

struct Grid {
    cols: usize,
    rows: usize,
    x_range: Vec<(usize, usize)>,
    y_cells: Vec<(usize, usize)>,
    acc: Vec<f64>,
    seen: Vec<u32>,
}

impl Grid {
    fn new(w: usize, h: usize, cols: usize, rows: usize) -> Self {
        let span = |i: usize, n: usize, len: usize| {
            let lo = i * len / n;
            (lo, ((i + 1) * len / n).max(lo + 1).min(len))
        };
        let x_range = (0..cols).map(|c| span(c, cols, w)).collect();
        let mut y_cells = vec![(usize::MAX, 0usize); h];
        for r in 0..rows {
            let (lo, hi) = span(r, rows, h);
            for cell in &mut y_cells[lo..hi] {
                cell.0 = cell.0.min(r);
                cell.1 = cell.1.max(r + 1);
            }
        }
        Self {
            cols,
            rows,
            x_range,
            y_cells,
            acc: vec![0.0; cols * rows],
            seen: vec![0; rows],
        }
    }

    fn push_row(&mut self, y: usize, lum: &[u16]) {
        let (r0, r1) = self.y_cells[y];
        if r0 >= r1 {
            return;
        }
        for c in 0..self.cols {
            let (x0, x1) = self.x_range[c];
            let sum: u32 = lum[x0..x1].iter().map(|&v| u32::from(v)).sum();
            let avg = f64::from(sum) / (x1 - x0) as f64;
            for r in r0..r1 {
                self.acc[r * self.cols + c] += avg;
            }
        }
        for r in r0..r1 {
            self.seen[r] += 1;
        }
    }

    fn finish(&self) -> Vec<f64> {
        let mut out = self.acc.clone();
        for r in 0..self.rows {
            let n = f64::from(self.seen[r].max(1));
            for v in &mut out[r * self.cols..(r + 1) * self.cols] {
                *v /= n;
            }
        }
        out
    }
}

fn dct_hash(thumb: &[f64], flat_stddev: f64) -> Option<u64> {
    let n = DCT_SIDE as f64;
    let mean = thumb.iter().sum::<f64>() / thumb.len() as f64;
    let variance = thumb.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / thumb.len() as f64;
    if variance.sqrt() < flat_stddev {
        return None;
    }
    let mut basis = [[0.0f64; DCT_SIDE]; DCT_KEEP];
    for (u, row) in basis.iter_mut().enumerate() {
        for (x, v) in row.iter_mut().enumerate() {
            *v = (std::f64::consts::PI * (2.0 * x as f64 + 1.0) * u as f64 / (2.0 * n)).cos();
        }
    }
    let mut tmp = [[0.0f64; DCT_SIDE]; DCT_KEEP];
    for u in 0..DCT_KEEP {
        for y in 0..DCT_SIDE {
            let b = basis[u][y];
            for x in 0..DCT_SIDE {
                tmp[u][x] += b * thumb[y * DCT_SIDE + x];
            }
        }
    }
    let mut coef = [0.0f64; DCT_KEEP * DCT_KEEP];
    for u in 0..DCT_KEEP {
        for v in 0..DCT_KEEP {
            coef[u * DCT_KEEP + v] = (0..DCT_SIDE).map(|x| tmp[u][x] * basis[v][x]).sum();
        }
    }
    let mut ac: Vec<f64> = coef[1..].to_vec();
    ac.sort_by(|a, b| a.total_cmp(b));
    let median = ac[ac.len() / 2];
    let mut bits = 0u64;
    for (i, &c) in coef.iter().enumerate().skip(1) {
        if c > median {
            bits |= 1 << i;
        }
    }
    Some(bits)
}

fn gradient_hash(grid: &[f64]) -> u64 {
    let mut bits = 0u64;
    for r in 0..GRAD_ROWS {
        for c in 0..GRAD_COLS - 1 {
            if grid[r * GRAD_COLS + c] > grid[r * GRAD_COLS + c + 1] {
                bits |= 1 << (r * (GRAD_COLS - 1) + c);
            }
        }
    }
    bits
}

#[derive(Debug, Clone)]
pub struct ScannedImage {
    pub path: PathBuf,
    pub exact_hash: String,
    pub hash: Option<PerceptualHash>,
}

impl ScannedImage {
    pub fn new(path: PathBuf, fp: &ImageFingerprint) -> Self {
        Self {
            path,
            exact_hash: fp.exact_hash.clone(),
            hash: fp.hash,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ImageEdge {
    relation: Relation,
    a: usize,
    b: usize,
    distance: Option<u32>,
}

impl ImageEdge {
    fn similarity(&self) -> f64 {
        self.distance
            .map_or(1.0, |d| 1.0 - f64::from(d) / f64::from(IMAGE_HASH_BITS))
    }

    fn strength(&self) -> f64 {
        let base = if self.relation == Relation::Exact {
            2.0
        } else {
            1.0
        };
        base + self.similarity()
    }
}

pub fn cluster_images(images: &[ScannedImage], threshold: f64) -> Vec<Family> {
    let k = max_distance(threshold);
    let mut uf = UnionFind::new(images.len());
    let mut edges: Vec<ImageEdge> = Vec::new();

    let mut by_hash: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, img) in images.iter().enumerate() {
        by_hash.entry(&img.exact_hash).or_default().push(i);
    }
    let mut reps: Vec<usize> = Vec::new();
    for (i, img) in images.iter().enumerate() {
        let group = &by_hash[img.exact_hash.as_str()];
        if group[0] != i {
            uf.union(group[0], i);
            edges.push(ImageEdge {
                relation: Relation::Exact,
                a: group[0],
                b: i,
                distance: images[group[0]].hash.map(|_| 0),
            });
        } else if img.hash.is_some() {
            reps.push(i);
        }
    }

    let hashes: Vec<u128> = reps
        .iter()
        .map(|&i| images[i].hash.map_or(0, |h| h.0))
        .collect();
    let index = MultiIndex::build(&hashes, k);
    const CHUNK: usize = 1024;
    for start in (0..reps.len()).step_by(CHUNK) {
        let end = (start + CHUNK).min(reps.len());
        let found: Vec<Vec<(usize, u32)>> = (start..end)
            .into_par_iter()
            .map(|p| index.within(&hashes, p, k))
            .collect();
        for (p, partners) in (start..end).zip(found) {
            for (q, distance) in partners {
                let (a, b) = (reps[p], reps[q]);
                if uf.find(a) != uf.find(b) {
                    uf.union(a, b);
                    edges.push(ImageEdge {
                        relation: Relation::Near,
                        a,
                        b,
                        distance: Some(distance),
                    });
                }
            }
        }
    }

    assemble(images, &mut uf, edges)
}

fn assemble(images: &[ScannedImage], uf: &mut UnionFind, edges: Vec<ImageEdge>) -> Vec<Family> {
    let mut components: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in 0..images.len() {
        components.entry(uf.find(i)).or_default().push(i);
    }
    let mut groups: Vec<Vec<usize>> = components.into_values().filter(|g| g.len() >= 2).collect();
    groups.sort_by_key(|g| g[0]);

    let mut family_of: Vec<Option<usize>> = vec![None; images.len()];
    for (id, group) in groups.iter().enumerate() {
        for &i in group {
            family_of[i] = Some(id);
        }
    }
    let mut by_family: Vec<Vec<ImageEdge>> = vec![Vec::new(); groups.len()];
    for edge in edges {
        if let Some(id) = family_of[edge.a] {
            by_family[id].push(edge);
        }
    }

    groups
        .into_iter()
        .zip(by_family)
        .enumerate()
        .map(|(id, (group, mut edges))| {
            edges.sort_by(|x, y| {
                y.strength()
                    .total_cmp(&x.strength())
                    .then_with(|| (x.a, x.b).cmp(&(y.a, y.b)))
            });
            let members = group.iter().map(|&i| member(images, i, &edges)).collect();
            Family {
                id: id as u32,
                members,
                edges: edges
                    .iter()
                    .map(|e| FamilyEdge {
                        relation: e.relation,
                        a: images[e.a].path.clone(),
                        b: images[e.b].path.clone(),
                        near_score: e.similarity(),
                        jaccard: None,
                        containment: None,
                        hamming: e.distance,
                    })
                    .collect(),
            }
        })
        .collect()
}

fn member(images: &[ScannedImage], i: usize, edges: &[ImageEdge]) -> FamilyMember {
    let edge = edges.iter().find(|e| e.a == i || e.b == i);
    FamilyMember {
        path: images[i].path.clone(),
        exact_hash: images[i].exact_hash.clone(),
        relation: edge.map_or(Relation::Near, |e| e.relation),
        joined_with: edge.map(|e| images[if e.a == i { e.b } else { e.a }].path.clone()),
        near_score: edge.map(ImageEdge::similarity),
        jaccard: None,
        containment: None,
        hamming: edge.and_then(|e| e.distance),
    }
}

struct MultiIndex {
    bounds: Vec<(u32, u32)>,
    tables: Vec<Vec<(u64, u32)>>,
}

fn chunk_value(hash: u128, lo: u32, hi: u32) -> u64 {
    let width = hi - lo;
    let mask = if width == 64 {
        u64::MAX
    } else {
        (1u64 << width) - 1
    };
    (hash >> lo) as u64 & mask
}

impl MultiIndex {
    fn build(hashes: &[u128], k: u32) -> Self {
        let chunks = (k as usize + 1).clamp(2, IMAGE_HASH_BITS as usize);
        let bounds: Vec<(u32, u32)> = (0..chunks)
            .map(|c| {
                (
                    (c as u32 * IMAGE_HASH_BITS) / chunks as u32,
                    ((c as u32 + 1) * IMAGE_HASH_BITS) / chunks as u32,
                )
            })
            .collect();
        let tables = bounds
            .par_iter()
            .map(|&(lo, hi)| {
                let mut table: Vec<(u64, u32)> = hashes
                    .iter()
                    .enumerate()
                    .map(|(p, &h)| (chunk_value(h, lo, hi), p as u32))
                    .collect();
                table.sort_unstable();
                table
            })
            .collect();
        Self { bounds, tables }
    }

    fn within(&self, hashes: &[u128], p: usize, k: u32) -> Vec<(usize, u32)> {
        let query = hashes[p];
        let mut found: Vec<u32> = Vec::new();
        for (&(lo, hi), table) in self.bounds.iter().zip(&self.tables) {
            let key = chunk_value(query, lo, hi);
            let start = table.partition_point(|&e| e < (key, p as u32 + 1));
            found.extend(
                table[start..]
                    .iter()
                    .take_while(|&&(value, _)| value == key)
                    .map(|&(_, q)| q),
            );
        }
        found.sort_unstable();
        found.dedup();
        found
            .into_iter()
            .filter_map(|q| {
                let d = (query ^ hashes[q as usize]).count_ones();
                (d <= k).then_some((q as usize, d))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0
        }
        fn hash(&mut self) -> u128 {
            u128::from(self.next()) << 64 | u128::from(self.next())
        }
    }

    fn image(i: usize, hash: Option<u128>, exact: &str) -> ScannedImage {
        ScannedImage {
            path: PathBuf::from(format!("img{i}")),
            exact_hash: exact.to_string(),
            hash: hash.map(PerceptualHash),
        }
    }

    fn brute_force(images: &[ScannedImage], k: u32) -> Vec<Vec<usize>> {
        let mut uf = UnionFind::new(images.len());
        for i in 0..images.len() {
            for j in i + 1..images.len() {
                let same = images[i].exact_hash == images[j].exact_hash;
                let close = match (images[i].hash, images[j].hash) {
                    (Some(a), Some(b)) => a.distance(b) <= k,
                    _ => false,
                };
                if same || close {
                    uf.union(i, j);
                }
            }
        }
        let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
        for i in 0..images.len() {
            groups.entry(uf.find(i)).or_default().push(i);
        }
        let mut out: Vec<Vec<usize>> = groups.into_values().filter(|g| g.len() >= 2).collect();
        out.sort();
        out
    }

    fn partition(families: &[Family]) -> Vec<Vec<usize>> {
        let mut out: Vec<Vec<usize>> = families
            .iter()
            .map(|f| {
                let mut g: Vec<usize> = f
                    .members
                    .iter()
                    .map(|m| m.path.to_str().unwrap()[3..].parse().unwrap())
                    .collect();
                g.sort_unstable();
                g
            })
            .collect();
        out.sort();
        out
    }

    fn corpus(seed: u64, k: u32) -> Vec<ScannedImage> {
        let mut rng = Lcg(seed);
        let mut images = Vec::new();
        let push = |hash: Option<u128>, exact: String, images: &mut Vec<ScannedImage>| {
            let i = images.len();
            images.push(image(i, hash, &exact));
        };
        for cluster in 0..60u32 {
            let base = rng.hash();
            for member in 0..4 {
                let mut h = base;
                let flips = rng.next() as u32 % (2 * k + 2);
                for _ in 0..flips {
                    h ^= 1u128 << (rng.next() % 128);
                }
                push(Some(h), format!("c{cluster}m{member}"), &mut images);
            }
        }
        for loner in 0..80 {
            push(Some(rng.hash()), format!("l{loner}"), &mut images);
        }
        let shared = rng.hash();
        for _ in 0..3 {
            push(Some(shared), "same".to_string(), &mut images);
        }
        for n in 0..3 {
            push(None, format!("flat{}", n % 2), &mut images);
        }
        images
    }

    #[test]
    fn multi_index_finds_exactly_the_pairs_brute_force_finds() {
        for k in [0u32, 1, 2, 5, 12, 20, 40] {
            let threshold = 1.0 - f64::from(k) / f64::from(IMAGE_HASH_BITS);
            assert_eq!(max_distance(threshold), k);
            for seed in 1..=4 {
                let images = corpus(seed * 7919 + u64::from(k), k);
                let got = partition(&cluster_images(&images, threshold));
                assert_eq!(got, brute_force(&images, k), "k={k} seed={seed}");
            }
        }
    }

    #[test]
    fn families_report_hamming_evidence() {
        let base = 0xF0F0_F0F0_F0F0_F0F0_0F0F_0F0F_0F0F_0F0Fu128;
        let images = vec![
            image(0, Some(base), "a"),
            image(1, Some(base ^ 0b111), "b"),
            image(2, Some(base), "c"),
        ];
        let families = cluster_images(&images, DEFAULT_IMAGE_THRESHOLD);
        assert_eq!(families.len(), 1);
        let family = &families[0];
        assert_eq!(family.members.len(), 3);
        assert!(family.edges.iter().all(|e| e.relation == Relation::Near));
        let best = &family.edges[0];
        assert_eq!(best.hamming, Some(0));
        assert_eq!(best.near_score, 1.0);
        assert!(best.jaccard.is_none() && best.containment.is_none());
        let far = family.edges.iter().find(|e| e.hamming == Some(3)).unwrap();
        assert!((far.near_score - (1.0 - 3.0 / 128.0)).abs() < 1e-12);
    }

    #[test]
    fn exact_pixels_beat_near_in_member_evidence() {
        let base = 0x1234_5678_9abc_def0_0fed_cba9_8765_4321u128;
        let images = vec![
            image(0, Some(base), "same"),
            image(1, Some(base), "same"),
            image(2, Some(base ^ 1), "other"),
        ];
        let families = cluster_images(&images, DEFAULT_IMAGE_THRESHOLD);
        assert_eq!(families.len(), 1);
        let by_path = |p: &str| {
            families[0]
                .members
                .iter()
                .find(|m| m.path == Path::new(p))
                .unwrap()
        };
        assert_eq!(by_path("img1").relation, Relation::Exact);
        assert_eq!(by_path("img2").relation, Relation::Near);
    }

    #[test]
    fn avif_over_the_byte_cap_is_refused_before_decoding() {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/avif/scene_q60.avif");
        assert!(decode_avif(&fixture, 73_728).is_ok());
        let err = decode_avif(&fixture, 73_727).unwrap_err().to_string();
        assert!(err.contains("too large"), "{err}");
    }

    #[test]
    fn nothing_to_cluster_yields_no_families() {
        assert!(cluster_images(&[], 0.9).is_empty());
        let one = vec![image(0, Some(1), "a")];
        assert!(cluster_images(&one, 0.9).is_empty());
    }

    #[test]
    fn grid_handles_sources_smaller_than_the_grid() {
        let mut grid = Grid::new(3, 2, DCT_SIDE, DCT_SIDE);
        grid.push_row(0, &[10, 20, 30]);
        grid.push_row(1, &[40, 50, 60]);
        let cells = grid.finish();
        assert_eq!(cells.len(), DCT_SIDE * DCT_SIDE);
        assert!(cells.iter().all(|v| (10.0..=60.0).contains(v)));
        assert_eq!(cells[0], 10.0);
        assert_eq!(cells[DCT_SIDE * DCT_SIDE - 1], 60.0);
    }

    #[test]
    fn grid_averages_blocks_of_a_larger_source() {
        let mut grid = Grid::new(64, 64, 32, 32);
        for y in 0..64 {
            let row: Vec<u16> = (0..64).map(|x| if x < 32 { 0 } else { 200 }).collect();
            grid.push_row(y, &row);
        }
        let cells = grid.finish();
        assert_eq!(cells[0], 0.0);
        assert_eq!(cells[31], 200.0);
    }
}
