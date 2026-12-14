//! Interpret the comparison, without another solve or any image-sized scratch space.
//! All colour errors are in display RGB8. Corrections point from render to fitted reference.

use super::{BlockMatch, Similarity, cell_rect};
use image::RgbImage;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Geometry {
    Flat,
    Ambiguous,
    Aligned,
    Offset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Residual {
    Same,
    Small,
    Fine,
    Mixed,
    Coherent,
    Ambiguous,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hotspot {
    /// [x, y, width, height] in render pixels.
    pub crop_px: [u32; 4],
    pub mae8: f64,
    pub to_ref_rgb8: [i16; 3],
}

#[derive(Debug, Clone, PartialEq)]
pub struct Guide {
    pub geometry: Geometry,
    pub inliers: usize,
    pub edge_overlap: Option<f64>,
    pub mae8: f64,
    pub residual: Residual,
    pub hotspot: Option<Hotspot>,
    pub ev_approx: Option<f64>,
    pub cast_rgb8: Option<[i16; 3]>,
    pub contrast_x: Option<f64>,
}

fn geometry(
    matches: &[BlockMatch],
    cells: &[Cell],
    t: Similarity,
    w: u32,
    h: u32,
    overlap: Option<f64>,
) -> (Geometry, usize) {
    if overlap.is_none() {
        return (Geometry::Flat, 0);
    }
    let (width, height) = (f64::from(w), f64::from(h));
    let tolerance = (0.005 * width.hypot(height)).max(1.5);
    let (mut strong, mut inliers) = (0, 0);
    let (mut lo, mut hi) = ([width, height], [0.0_f64; 2]);
    for (m, cell) in matches.iter().zip(cells) {
        // Windowed correlation also matches a shifted linear ramp almost
        // perfectly. Only count patches with structure beyond a slope.
        if m.response < 0.55 || !cell.textured {
            continue;
        }
        strong += 1;
        let [x, y] = t.apply(m.center, w, h);
        let dx = x - m.center[0] - m.shift[0];
        let dy = y - m.center[1] - m.shift[1];
        if (0.0..width).contains(&x) && (0.0..height).contains(&y) && dx.hypot(dy) <= tolerance {
            inliers += 1;
            for k in 0..2 {
                lo[k] = lo[k].min(m.center[k]);
                hi[k] = hi[k].max(m.center[k]);
            }
        }
    }
    // Require a majority of responsive cells, at least a quarter of the grid, and
    // support spread over both axes. One local match is not a camera measurement.
    if w.min(h) < 16
        || cells.len() != matches.len()
        || inliers < matches.len().div_ceil(4).max(4)
        || 2 * inliers <= strong
        || hi[0] - lo[0] < width * 0.2
        || hi[1] - lo[1] < height * 0.2
    {
        return (Geometry::Ambiguous, inliers);
    }
    // A centred zoom or roll can have zero centre shift.
    let moved = [[0.0, 0.0], [width, 0.0], [0.0, height], [width, height]]
        .iter()
        .any(|&p| {
            let [x, y] = t.apply(p, w, h);
            (x - p[0]).hypot(y - p[1]) >= 0.75
        });
    (
        if moved {
            Geometry::Offset
        } else {
            Geometry::Aligned
        },
        inliers,
    )
}

#[derive(Default)]
struct Cell {
    crop: [u32; 4],
    pixels: f64,
    rgb_sum: [[f64; 3]; 2],
    luma: [f64; 2],
    spread: [f64; 2],
    textured: bool,
    strong_pixels: u32,
    absolute: f64,
    coarse: f64,
}

fn luma([r, g, b]: [f64; 3]) -> f64 {
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// Median absolute diagonal Haar coefficient in display levels. A constant
/// or a linear gradient cancels; a few hard edges cannot dominate the median.
/// Texture also registers: this is not an estimate of the path-tracer's noise.
pub(super) fn detail8(img: &RgbImage) -> f64 {
    let l = |x, y| luma(img.get_pixel(x, y).0.map(f64::from));
    let mut histogram = [0u32; 255 * 8 + 1];
    for y in (1..img.height()).step_by(2) {
        for x in (1..img.width()).step_by(2) {
            let d = (l(x, y) + l(x - 1, y - 1) - l(x - 1, y) - l(x, y - 1)) * 0.5;
            histogram[(8.0 * d.abs()).round() as usize] += 1;
        }
    }
    let mut n = ((img.width() / 2) * (img.height() / 2)).div_ceil(2);
    for (i, count) in histogram.into_iter().enumerate() {
        if count >= n {
            return i as f64 / 8.0;
        }
        n -= count;
    }
    0.0
}

// Compare the RGB residual with its box average: fine, alternating differences
// cancel; coherent changes survive. Sum *absolute* block errors so that two patches
// of opposite sign in a cell don't hide each other.
fn cell(
    render: &RgbImage,
    reference: &RgbImage,
    [x, y, right, bottom]: [u32; 4],
    block: u32,
) -> Cell {
    let mut c = Cell {
        crop: [x, y, right - x, bottom - y],
        pixels: f64::from(right - x) * f64::from(bottom - y),
        ..Cell::default()
    };
    // Detrend the block means using their best-fitting plane. On
    // this rectangular grid the centred x and y columns are orthogonal,
    // including when the last row/column has partial blocks.
    let mut slope = [[0.0; 2]; 2];
    let mut norm = [0.0; 2];
    for by in (y..bottom).step_by(block as usize) {
        for bx in (x..right).step_by(block as usize) {
            let (end_x, end_y) = ((bx + block).min(right), (by + block).min(bottom));
            let n = f64::from((end_x - bx) * (end_y - by));
            let mut sums = [[0u32; 3]; 2];
            let mut absolute = 0u32;
            for row in by..end_y {
                for col in bx..end_x {
                    let a = render.get_pixel(col, row);
                    let b = reference.get_pixel(col, row);
                    for k in 0..3 {
                        sums[0][k] += u32::from(a[k]);
                        sums[1][k] += u32::from(b[k]);
                        absolute += u32::from(a[k].abs_diff(b[k]));
                    }
                }
            }
            c.absolute += f64::from(absolute);
            let coarse: u32 = sums[0]
                .into_iter()
                .zip(sums[1])
                .map(|(a, b)| a.abs_diff(b))
                .sum();
            c.coarse += f64::from(coarse);
            if f64::from(coarse) >= 3.0 * 32.0 * n {
                c.strong_pixels += (end_x - bx) * (end_y - by);
            }
            let dx = f64::from(bx - x) - f64::from(right - end_x);
            let dy = f64::from(by - y) - f64::from(bottom - end_y);
            norm[0] += n * dx * dx;
            norm[1] += n * dy * dy;
            for (i, sum) in sums.iter().enumerate() {
                let rgb = sum.map(f64::from);
                for (v, s) in c.rgb_sum[i].iter_mut().zip(rgb) {
                    *v += s;
                }
                let light = luma(rgb);
                c.spread[i] += light.powi(2) / n;
                slope[i][0] += dx * light;
                slope[i][1] += dy * light;
            }
        }
    }
    for i in 0..2 {
        c.luma[i] = luma(c.rgb_sum[i]) / c.pixels;
        c.spread[i] = (c.spread[i] / c.pixels - c.luma[i].powi(2)).max(0.0).sqrt();
    }
    // More than one display level RMS after removing the ramp, in
    // both views. Keep the original spread for measuring contrast.
    c.textured = slope.iter().zip(c.spread).all(|(s, spread)| {
        let plane = s[0].powi(2) / norm[0].max(1.0) + s[1].powi(2) / norm[1].max(1.0);
        spread.powi(2) - plane / c.pixels > 1.0
    });
    c
}

// Medians resist a local edit. Only suggest a global correction when a majority
// of the usable cells agree on its direction, with at least half the grid usable.
fn supported(
    cells: &[Cell],
    neutral: f64,
    margin: f64,
    value: impl Fn(&Cell) -> Option<f64>,
) -> Option<f64> {
    let mut v: Vec<_> = cells.iter().filter_map(value).collect();
    let n = v.len();
    if n == 0 || n * 2 < cells.len() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let (lower, upper) = (v[(n - 1) / 2], v[n / 2]);
    (lower > neutral + margin || upper < neutral - margin).then_some((lower + upper) / 2.0)
}

fn gain(c: &Cell) -> Option<f64> {
    let [a, b] = c.luma;
    (a.min(b) >= 5.0 && a.max(b) <= 250.0).then(|| b / a)
}

fn contrast(cells: &[Cell]) -> Option<f64> {
    supported(cells, 1.0, 0.05, |c| {
        let [a, b] = c.spread;
        if a.min(b) < 5.0 {
            return None;
        }
        Some(b / a / gain(c)?)
    })
}

/// Reuse the fitted pose. Only the block statistics need recomputing
/// when contrast would otherwise measure interpolation blur.
pub(super) fn native_contrast(
    render: &RgbImage,
    reference: &RgbImage,
    grid: u32,
    scale: f64,
) -> Option<f64> {
    let (w, h) = render.dimensions();
    // Match the footprint of four render pixels, down to one native
    // pixel. Four *more* pixels of blur here would hide real changes.
    let block = (4.0 / scale).round().max(1.0) as u32;
    let cells: Vec<_> = (0..grid * grid)
        .map(|i| {
            cell(
                render,
                reference,
                cell_rect([i % grid, i / grid], w, h, grid),
                block,
            )
        })
        .collect();
    contrast(&cells)
}

fn photometry(cells: &[Cell], guide: &mut Guide) {
    // Display luma is not scene linear. This is a gamma-2.2 approximation, not an
    // inversion of the renderer's view transform.
    guide.ev_approx = supported(cells, 0.0, 0.05, |c| Some(2.2 * gain(c)?.log2()));
    let cast = std::array::from_fn(|k| {
        supported(cells, 0.0, 2.0, |c| {
            let scaled = c.rgb_sum[0][k] * gain(c)?;
            (scaled <= 255.0 * c.pixels).then(|| (c.rgb_sum[1][k] - scaled) / c.pixels)
        })
        .unwrap_or(0.0)
        .round() as i16
    });
    guide.cast_rgb8 = (cast != [0; 3]).then_some(cast);
    // Fine grain can itself inflate the apparent contrast of a smooth surface.
    if guide.residual == Residual::Fine {
        return;
    }
    guide.contrast_x = contrast(cells);
}

pub(super) fn measure(
    render: &RgbImage,
    reference: &RgbImage,
    grid: u32,
    matches: &[BlockMatch],
    transform: Similarity,
    edge_overlap: Option<f64>,
) -> (Guide, [[f64; 3]; 2]) {
    let (w, h) = render.dimensions();
    let cells: Vec<_> = matches
        .iter()
        .map(|m| cell_rect(m.cell, w, h, grid))
        .filter(|[x, y, right, bottom]| x < right && y < bottom)
        .map(|rect| cell(render, reference, rect, 4))
        .collect();
    let (geometry, inliers) = geometry(matches, &cells, transform, w, h, edge_overlap);
    // Also supply the original comparison means, saving a separate RGB pass.
    let pixels = (f64::from(w) * f64::from(h)).max(1.0);
    let rgb_mean = std::array::from_fn(|i| {
        std::array::from_fn(|k| {
            cells.iter().map(|c| c.rgb_sum[i][k]).sum::<f64>() / (255.0 * pixels)
        })
    });
    let channels = 3.0 * pixels;
    let mae8 = cells.iter().map(|c| c.absolute).sum::<f64>() / channels;
    let coarse = cells.iter().map(|c| c.coarse).sum::<f64>() / channels;
    let strength = |c: &Cell| c.coarse / (3.0 * c.pixels);
    let hotspot = cells
        .iter()
        .max_by(|a, b| strength(a).total_cmp(&strength(b)))
        // A few strongly mismatched blocks can be a small missing object
        // even when the whole cell averages below three display levels.
        .filter(|c| {
            w.min(h) >= 16
                && strength(c) > 2.0 * coarse
                && (strength(c) > 3.0 || c.strong_pixels >= 64)
        })
        .map(|c| Hotspot {
            crop_px: c.crop,
            mae8: c.absolute / (3.0 * c.pixels),
            to_ref_rgb8: std::array::from_fn(|k| {
                ((c.rgb_sum[1][k] - c.rgb_sum[0][k]) / c.pixels).round() as i16
            }),
        });
    let residual = if cells.is_empty() {
        Residual::Ambiguous
    } else if mae8 == 0.0 {
        Residual::Same
    } else if mae8 < 1.0 && hotspot.is_none() {
        Residual::Small
    } else if w.min(h) < 16 {
        Residual::Ambiguous
    } else if coarse >= 0.7 * mae8 {
        Residual::Coherent
    } else if coarse <= 0.4 * mae8 && geometry != Geometry::Offset {
        Residual::Fine
    } else {
        Residual::Mixed
    };
    let mut guide = Guide {
        geometry,
        inliers,
        edge_overlap,
        mae8,
        residual,
        hotspot,
        ev_approx: None,
        cast_rgb8: None,
        contrast_x: None,
    };
    // Compare tone only when cells correspond, or when the two frames are uniform.
    if geometry == Geometry::Aligned
        || (geometry == Geometry::Flat && cells.iter().all(|c| c.spread[0].max(c.spread[1]) < 1.0))
    {
        photometry(&cells, &mut guide);
    }
    (guide, rgb_mean)
}
