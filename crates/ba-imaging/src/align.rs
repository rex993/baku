//! Image alignment between a render and a reference image of the same size: block matching by
//! FFT cross-correlation, a global similarity transform fitted to the block matches, edges and
//! the edge (chamfer) distance between them, and mean luma and colour. Classical measures only,
//! deterministic: f64 arithmetic in a fixed order, no threads, so the same pixels give the same
//! numbers.
//!
//! Conventions: pixel coordinates are x right, y down, with (0, 0) the top-left pixel's
//! corner. A shift [dx, dy] says where the reference shows what the render shows: content at
//! render pixel p appears at reference pixel p + shift, so moving the render's content by
//! +dx, +dy lines it up with the reference. Luma is Rec. 709 (0.2126 R + 0.7152 G + 0.0722 B) of
//! the 8-bit display values, 0..1.

use image::{RgbImage, imageops};

mod guide;
pub use guide::{Geometry, Guide, Hotspot, Residual};

/// Luma of an RGB8 image, row-major, 0..1.
#[derive(Debug, Clone, PartialEq)]
pub struct Luma {
    pub width: u32,
    pub height: u32,
    pub data: Vec<f64>,
}

impl Luma {
    /// Rec. 709 luma of an RGB8 image.
    pub fn from_rgb8(img: &RgbImage) -> Self {
        let data = img
            .pixels()
            .map(|p| {
                (0.2126 * f64::from(p[0]) + 0.7152 * f64::from(p[1]) + 0.0722 * f64::from(p[2]))
                    / 255.0
            })
            .collect();
        Self {
            width: img.width(),
            height: img.height(),
            data,
        }
    }

    fn at(&self, x: i64, y: i64) -> Option<f64> {
        (x >= 0 && y >= 0 && x < i64::from(self.width) && y < i64::from(self.height))
            .then(|| self.data[(y as usize) * self.width as usize + x as usize])
    }

    /// Mean of `factor` x `factor` blocks (the last partial blocks too): one level of an image
    /// pyramid.
    pub fn box_down(&self, factor: u32) -> Self {
        if factor <= 1 {
            return self.clone();
        }
        let (w, h) = (self.width.div_ceil(factor), self.height.div_ceil(factor));
        let mut data = vec![0.0; (w * h) as usize];
        for y in 0..h {
            for x in 0..w {
                let (mut sum, mut n) = (0.0, 0.0);
                for yy in y * factor..((y + 1) * factor).min(self.height) {
                    for xx in x * factor..((x + 1) * factor).min(self.width) {
                        sum += self.data[(yy * self.width + xx) as usize];
                        n += 1.0;
                    }
                }
                data[(y * w + x) as usize] = sum / n;
            }
        }
        Self {
            width: w,
            height: h,
            data,
        }
    }
}

/// How a reference image was made the render's size: the centred crop of the reference that
/// has the render's aspect ratio, scaled uniformly to the render's size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReferenceFit {
    /// The reference file's size.
    pub source: [u32; 2],
    /// The crop of the reference used, [x, y, width, height] in reference pixels; the whole
    /// image when the aspects agree.
    pub crop: [u32; 4],
    /// Render pixels per reference pixel.
    pub scale: f64,
    /// The aspect ratios differ, so part of the reference was cropped away.
    pub aspect_differs: bool,
}

/// The reference made the render's `width` x `height`: its largest centred crop with the
/// render's aspect ratio (none when the aspects agree), resized with a Lanczos3 filter (not at
/// all when the sizes agree).
pub fn fit_reference(reference: &RgbImage, width: u32, height: u32) -> (RgbImage, ReferenceFit) {
    let (rw, rh) = reference.dimensions();
    let (w, h) = (u64::from(width), u64::from(height));
    let (cw, ch) = if u64::from(rw) * h > w * u64::from(rh) {
        // Wider than the render: keep the full height.
        (
            (((u64::from(rh) * w) as f64 / h as f64).round() as u32).clamp(1, rw),
            rh,
        )
    } else {
        (
            rw,
            (((u64::from(rw) * h) as f64 / w as f64).round() as u32).clamp(1, rh),
        )
    };
    let (cx, cy) = ((rw - cw) / 2, (rh - ch) / 2);
    let fit = ReferenceFit {
        source: [rw, rh],
        crop: [cx, cy, cw, ch],
        scale: f64::from(width) / f64::from(cw),
        aspect_differs: (cw, ch) != (rw, rh),
    };
    let cropped = if fit.aspect_differs {
        imageops::crop_imm(reference, cx, cy, cw, ch).to_image()
    } else {
        reference.clone()
    };
    let fitted = if (cw, ch) == (width, height) {
        cropped
    } else {
        imageops::resize(&cropped, width, height, imageops::FilterType::Lanczos3)
    };
    (fitted, fit)
}

// --------------------------------------------------------------------------- //
// FFT and phase correlation
// --------------------------------------------------------------------------- //

/// A radix-2 FFT of one power-of-two length: its bit-reversal permutation and twiddles
/// exp(-2 pi i k / n) for k < n / 2.
struct FftPlan {
    swaps: Vec<(usize, usize)>,
    cos: Vec<f64>,
    sin: Vec<f64>,
}

impl FftPlan {
    fn new(n: usize) -> Self {
        let bits = n.trailing_zeros();
        let swaps = (0..n)
            .map(|i| {
                (
                    i,
                    if bits == 0 {
                        0
                    } else {
                        i.reverse_bits() >> (usize::BITS - bits)
                    },
                )
            })
            .filter(|(i, j)| i < j)
            .collect();
        let angle = |k: usize| -2.0 * std::f64::consts::PI * k as f64 / n as f64;
        Self {
            swaps,
            cos: (0..n / 2).map(|k| angle(k).cos()).collect(),
            sin: (0..n / 2).map(|k| angle(k).sin()).collect(),
        }
    }

    /// The plan for length n, made once per thread.
    fn of(n: usize) -> std::rc::Rc<Self> {
        thread_local! {
            static PLANS: std::cell::RefCell<Vec<(usize, std::rc::Rc<FftPlan>)>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }
        PLANS.with(|plans| {
            let mut plans = plans.borrow_mut();
            if let Some((_, p)) = plans.iter().find(|(m, _)| *m == n) {
                return p.clone();
            }
            let p = std::rc::Rc::new(FftPlan::new(n));
            plans.push((n, p.clone()));
            p
        })
    }

    /// In-place FFT of `re`, `im` (this plan's length); `inverse` scales by 1/n.
    fn run(&self, re: &mut [f64], im: &mut [f64], inverse: bool) {
        let n = re.len();
        for &(i, j) in &self.swaps {
            re.swap(i, j);
            im.swap(i, j);
        }
        let sign = if inverse { -1.0 } else { 1.0 };
        let mut len = 2;
        while len <= n {
            let (half, stride) = (len / 2, n / len);
            for start in (0..n).step_by(len) {
                for k in 0..half {
                    let (cr, ci) = (self.cos[k * stride], sign * self.sin[k * stride]);
                    let (a, b) = (start + k, start + k + half);
                    let (tr, ti) = (re[b] * cr - im[b] * ci, re[b] * ci + im[b] * cr);
                    re[b] = re[a] - tr;
                    im[b] = im[a] - ti;
                    re[a] += tr;
                    im[a] += ti;
                }
            }
            len <<= 1;
        }
        if inverse {
            let scale = 1.0 / n as f64;
            for v in re.iter_mut().chain(im.iter_mut()) {
                *v *= scale;
            }
        }
    }
}

/// 2D FFT of a w x h (powers of two) row-major grid.
fn fft2(re: &mut [f64], im: &mut [f64], w: usize, h: usize, inverse: bool) {
    let (rows, cols) = (FftPlan::of(w), FftPlan::of(h));
    for row in 0..h {
        rows.run(
            &mut re[row * w..(row + 1) * w],
            &mut im[row * w..(row + 1) * w],
            inverse,
        );
    }
    let (mut cr, mut ci) = (vec![0.0; h], vec![0.0; h]);
    for col in 0..w {
        for row in 0..h {
            cr[row] = re[row * w + col];
            ci[row] = im[row * w + col];
        }
        cols.run(&mut cr, &mut ci, inverse);
        for row in 0..h {
            re[row * w + col] = cr[row];
            im[row * w + col] = ci[row];
        }
    }
}

/// Top-left corner of a pw x ph patch centred as near (cx, cy) as the image allows: inside it
/// when it fits, so no image border shows in the patch (a border lies at the same place in both
/// patches and would correlate at zero shift).
fn patch_origin(img: &Luma, cx: f64, cy: f64, pw: usize, ph: usize) -> (i64, i64) {
    let clamp = |o: f64, size: usize, extent: u32| {
        let o = o.round() as i64;
        let max = i64::from(extent) - size as i64;
        if max >= 0 { o.clamp(0, max) } else { o }
    };
    (
        clamp(cx - pw as f64 / 2.0, pw, img.width),
        clamp(cy - ph as f64 / 2.0, ph, img.height),
    )
}

/// The pw x ph patch of `img` with its top-left at (x0, y0), which may be fractional (sampled
/// bilinearly, edges clamped), its mean subtracted and a Hann window applied.
fn windowed_patch_at(img: &Luma, x0: f64, y0: f64, pw: usize, ph: usize) -> Vec<f64> {
    let (w, h) = (i64::from(img.width), i64::from(img.height));
    let v = |x: i64, y: i64| img.data[(y.clamp(0, h - 1) * w + x.clamp(0, w - 1)) as usize];
    let (fx, fy) = (x0.floor(), y0.floor());
    let (ax, ay) = (x0 - fx, y0 - fy);
    let (ix, iy) = (fx as i64, fy as i64);
    let mut patch = Vec::with_capacity(pw * ph);
    for y in 0..ph as i64 {
        for x in 0..pw as i64 {
            let (px, py) = (ix + x, iy + y);
            patch.push(
                v(px, py) * (1.0 - ax) * (1.0 - ay)
                    + v(px + 1, py) * ax * (1.0 - ay)
                    + v(px, py + 1) * (1.0 - ax) * ay
                    + v(px + 1, py + 1) * ax * ay,
            );
        }
    }
    let mean = patch.iter().sum::<f64>() / patch.len().max(1) as f64;
    let (hx, hy) = (hann(pw), hann(ph));
    for y in 0..ph {
        for x in 0..pw {
            let v = &mut patch[y * pw + x];
            *v = (*v - mean) * hx[x] * hy[y];
        }
    }
    patch
}

/// The Hann window of n samples.
fn hann(n: usize) -> Vec<f64> {
    (0..n)
        .map(|i| 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / n as f64).cos())
        .collect()
}

/// The pw x ph patch of `img` at (x0, y0), its mean subtracted and a Hann window applied;
/// pixels outside the image (only when the image is smaller than the patch) count as the mean.
fn windowed_patch(img: &Luma, x0: i64, y0: i64, pw: usize, ph: usize) -> Vec<f64> {
    let mut patch = vec![f64::NAN; pw * ph];
    let (mut sum, mut n) = (0.0, 0.0);
    for y in 0..ph {
        for x in 0..pw {
            if let Some(v) = img.at(x0 + x as i64, y0 + y as i64) {
                patch[y * pw + x] = v;
                sum += v;
                n += 1.0;
            }
        }
    }
    let mean = if n > 0.0 { sum / n } else { 0.0 };
    let (hx, hy) = (hann(pw), hann(ph));
    for y in 0..ph {
        for x in 0..pw {
            let v = &mut patch[y * pw + x];
            let centred = if v.is_nan() { 0.0 } else { *v - mean };
            *v = centred * hx[x] * hy[y];
        }
    }
    patch
}

/// Cross-correlation of two equally sized windowed, zero-mean patches by FFT: the shift d with
/// b(p) = a(p - d) at the correlation peak, refined to a fraction of a pixel by a parabola
/// through the peak and its neighbours on each axis, and the peak normalised by both patches'
/// energy (1 for identical content, near 0 for unrelated content). Plain rather than
/// phase-only correlation: whitening the spectrum amplifies the 8-bit quantisation noise of
/// real images and flattens the peak.
fn correlate(a: &[f64], b: &[f64], w: usize, h: usize) -> ([f64; 2], f64) {
    correlate_with(&Spectrum::of(a, w, h), b)
}

/// A windowed patch's FFT and energy, kept to correlate it with several patches.
struct Spectrum {
    re: Vec<f64>,
    im: Vec<f64>,
    energy: f64,
    w: usize,
    h: usize,
}

impl Spectrum {
    fn of(patch: &[f64], w: usize, h: usize) -> Self {
        let (mut re, mut im) = (patch.to_vec(), vec![0.0; w * h]);
        fft2(&mut re, &mut im, w, h, false);
        Self {
            re,
            im,
            energy: patch.iter().map(|v| v * v).sum(),
            w,
            h,
        }
    }
}

/// [`correlate`] with the first patch's spectrum already taken.
fn correlate_with(a: &Spectrum, b: &[f64]) -> ([f64; 2], f64) {
    let (w, h) = (a.w, a.h);
    let norm = (a.energy * b.iter().map(|v| v * v).sum::<f64>()).sqrt();
    let (ar, ai) = (&a.re, &a.im);
    let (mut br, mut bi) = (b.to_vec(), vec![0.0; w * h]);
    fft2(&mut br, &mut bi, w, h, false);
    let (mut cr, mut ci) = (vec![0.0; w * h], vec![0.0; w * h]);
    for k in 0..w * h {
        // B * conj(A).
        cr[k] = br[k] * ar[k] + bi[k] * ai[k];
        ci[k] = bi[k] * ar[k] - br[k] * ai[k];
    }
    fft2(&mut cr, &mut ci, w, h, true);
    let mut best = 0;
    for k in 1..w * h {
        if cr[k] > cr[best] {
            best = k;
        }
    }
    let (px, py) = (best % w, best / w);
    let at = |x: usize, y: usize| cr[(y % h) * w + (x % w)];
    let sub = |m: f64, c: f64, p: f64| {
        let d = m - 2.0 * c + p;
        if d < -1e-12 {
            (0.5 * (m - p) / d).clamp(-0.5, 0.5)
        } else {
            0.0
        }
    };
    let c = at(px, py);
    let fx = sub(at(px + w - 1, py), c, at(px + 1, py));
    let fy = sub(at(px, py + h - 1), c, at(px, py + 1));
    let signed = |p: usize, n: usize| {
        if p > n / 2 {
            p as f64 - n as f64
        } else {
            p as f64
        }
    };
    let response = if norm > 1e-12 { c / norm } else { 0.0 };
    ([signed(px, w) + fx, signed(py, h) + fy], response)
}

// --------------------------------------------------------------------------- //
// Block matching and the global transform
// --------------------------------------------------------------------------- //

/// One cell of a block match between a render and a reference.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BlockMatch {
    /// [column, row] of the cell in the grid, from the top-left.
    pub cell: [u32; 2],
    /// The cell's centre in render pixels.
    pub center: [f64; 2],
    /// Where the reference shows the render's content at `center`, relative to it, in pixels.
    pub shift: [f64; 2],
    /// Normalised cross-correlation at the match, about 1 for a clean match and near 0 for
    /// none: a weight for the match, not a threshold.
    pub response: f64,
}

fn pow2_at_least(n: u32) -> usize {
    (n.max(2) as usize).next_power_of_two()
}

/// The gross shift of the whole reference against the whole render, from the cross-correlation
/// of both box-filtered to at most 256 px on the long side.
pub fn coarse_shift(render: &Luma, reference: &Luma) -> [f64; 2] {
    let factor = render.width.max(render.height).div_ceil(256).max(1);
    let (a, b) = (render.box_down(factor), reference.box_down(factor));
    let (pw, ph) = (pow2_at_least(a.width), pow2_at_least(a.height));
    let (shift, _) = correlate(
        &windowed_patch(&a, 0, 0, pw, ph),
        &windowed_patch(&b, 0, 0, pw, ph),
        pw,
        ph,
    );
    [shift[0] * f64::from(factor), shift[1] * f64::from(factor)]
}

/// Block matching of a render against a reference of the same size on a `cols` x `rows` grid:
/// the gross shift from whole-image cross-correlation, then per cell the cross-correlation of
/// a windowed power-of-two patch of the render around the cell centre (at least the cell's
/// size, at most the image's, kept inside the image) with the reference's patch at the same
/// place moved by that shift, refined twice with the reference patch resampled at the shift
/// found so far (the residual is then a fraction of a pixel, where the peak is most accurate).
/// A match's `center` is its render patch's centre. Cells in row-major order.
pub fn block_match(render: &Luma, reference: &Luma, cols: u32, rows: u32) -> Vec<BlockMatch> {
    assert_eq!(
        (render.width, render.height),
        (reference.width, reference.height),
        "block_match needs images of the same size"
    );
    let (cols, rows) = (cols.max(1), rows.max(1));
    let cell = render
        .width
        .div_ceil(cols)
        .max(render.height.div_ceil(rows));
    let factor = cell.div_ceil(MATCH_CELL_MAX).max(1);
    if factor == 1 {
        return match_level(render, reference, cols, rows);
    }
    // Large cells: match box-filtered images whose cells are at most MATCH_CELL_MAX px, then
    // refine each match at full resolution on a MATCH_CELL_MAX patch around the cell centre.
    let k = f64::from(factor);
    let coarse = match_level(
        &render.box_down(factor),
        &reference.box_down(factor),
        cols,
        rows,
    );
    let fit = |extent: u32| {
        let p = MATCH_CELL_MAX as usize;
        if p as u32 <= extent {
            p
        } else {
            pow2_at_least(extent) / 2
        }
    };
    let (pw, ph) = (fit(render.width), fit(render.height));
    coarse
        .into_iter()
        .map(|m| {
            let [col, row] = m.cell;
            let cx = f64::from(col * render.width / cols + (col + 1) * render.width / cols) / 2.0;
            let cy = f64::from(row * render.height / rows + (row + 1) * render.height / rows) / 2.0;
            let (ax, ay) = patch_origin(render, cx, cy, pw, ph);
            let a = Spectrum::of(&windowed_patch(render, ax, ay, pw, ph), pw, ph);
            let mut shift = [m.shift[0] * k, m.shift[1] * k];
            let mut response = m.response;
            for limit in [k, 1.0] {
                let b = windowed_patch_at(
                    reference,
                    ax as f64 + shift[0],
                    ay as f64 + shift[1],
                    pw,
                    ph,
                );
                let (residual, r) = correlate_with(&a, &b);
                // A residual within the coarse level's pixel (then a fraction of one) refines;
                // a larger one is another peak.
                if residual[0].abs() <= limit && residual[1].abs() <= limit {
                    shift = [shift[0] + residual[0], shift[1] + residual[1]];
                    response = r;
                }
            }
            BlockMatch {
                cell: m.cell,
                center: [ax as f64 + pw as f64 / 2.0, ay as f64 + ph as f64 / 2.0],
                shift,
                response,
            }
        })
        .collect()
}

/// Cells and patches of the block matching are at most this many pixels on a side: larger
/// cells are matched on box-filtered images first, then refined at full resolution on a patch
/// of this size (a power of two, for the FFT).
const MATCH_CELL_MAX: u32 = 128;

/// A cell to match with its expected shift: where the reference should show the render's
/// content at `center`, relative to it (from a pose, or a coarser level's match).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CellPrior {
    pub cell: [u32; 2],
    pub center: [f64; 2],
    pub shift: [f64; 2],
}

/// Guided block matching: per cell, a windowed `patch` x `patch` patch of the render around
/// `center` (a power of two, at most the image; kept inside it) cross-correlated with the
/// reference's patch at the cell's expected shift, refined as [`block_match`] refines. The
/// search reaches half a patch around the expected shift. Cells in the given order.
pub fn match_cells(
    render: &Luma,
    reference: &Luma,
    cells: &[CellPrior],
    patch: u32,
) -> Vec<BlockMatch> {
    assert_eq!(
        (render.width, render.height),
        (reference.width, reference.height),
        "match_cells needs images of the same size"
    );
    let fit = |extent: u32| {
        let p = pow2_at_least(patch);
        if p as u32 <= extent {
            p
        } else {
            pow2_at_least(extent) / 2
        }
    };
    let (pw, ph) = (fit(render.width), fit(render.height));
    cells
        .iter()
        .map(|c| {
            let (ax, ay) = patch_origin(render, c.center[0], c.center[1], pw, ph);
            let (shift, response) = match_patch(render, reference, ax, ay, pw, ph, c.shift);
            BlockMatch {
                cell: c.cell,
                center: [ax as f64 + pw as f64 / 2.0, ay as f64 + ph as f64 / 2.0],
                shift,
                response,
            }
        })
        .collect()
}

/// Where the reference shows the render's pw x ph patch at (ax, ay): the FFT cross-correlation
/// of that patch with the reference's patch at the expected shift (rounded, kept inside the
/// image) finds the peak within half a patch, then [`refine_shift`] makes it exact.
fn match_patch(
    render: &Luma,
    reference: &Luma,
    ax: i64,
    ay: i64,
    pw: usize,
    ph: usize,
    expected: [f64; 2],
) -> ([f64; 2], f64) {
    let center = [ax as f64 + pw as f64 / 2.0, ay as f64 + ph as f64 / 2.0];
    let (bx, by) = patch_origin(
        reference,
        center[0] + expected[0].round(),
        center[1] + expected[1].round(),
        pw,
        ph,
    );
    let a = Spectrum::of(&windowed_patch(render, ax, ay, pw, ph), pw, ph);
    let b = windowed_patch(reference, bx, by, pw, ph);
    let (first, mut response) = correlate_with(&a, &b);
    let mut shift = [(bx - ax) as f64 + first[0], (by - ay) as f64 + first[1]];
    if let Some(climbed) = climb_shift(render, reference, ax, ay, pw, ph, shift) {
        shift = climbed;
    }
    // Within a pixel of the peak the windowed correlation is exact: two sub-pixel refinements.
    for _ in 0..2 {
        let b = windowed_patch_at(
            reference,
            ax as f64 + shift[0],
            ay as f64 + shift[1],
            pw,
            ph,
        );
        let (residual, r) = correlate_with(&a, &b);
        // Only a sub-pixel residual refines; a larger one is another peak.
        if residual[0].abs() <= 1.0 && residual[1].abs() <= 1.0 {
            shift = [shift[0] + residual[0], shift[1] + residual[1]];
            response = r;
        }
    }
    (shift, response)
}

/// The render's pw x ph patch at (ax, ay) as a zero-mean template, and its norm.
fn template(render: &Luma, ax: i64, ay: i64, pw: usize, ph: usize) -> (Vec<f64>, f64) {
    let (w, h) = (i64::from(render.width), i64::from(render.height));
    let mut t: Vec<f64> = (0..ph as i64)
        .flat_map(|y| (0..pw as i64).map(move |x| (x, y)))
        .map(|(x, y)| {
            render.data[((ay + y).clamp(0, h - 1) * w + (ax + x).clamp(0, w - 1)) as usize]
        })
        .collect();
    let mean = t.iter().sum::<f64>() / t.len() as f64;
    t.iter_mut().for_each(|v| *v -= mean);
    let norm = t.iter().map(|v| v * v).sum::<f64>().sqrt();
    (t, norm)
}

/// How far from its expected shift a match is found, as a fraction of the patch: the climb's
/// reach (beyond it the correlation has another peak).
pub const MATCH_REACH: f64 = 0.25;

/// The shift to within a pixel of the peak near `shift`: a windowed FFT correlation of partly
/// overlapping patches peaks short of the true shift (pulled toward the patches' current
/// alignment), so the peak is climbed in the image instead. The render patch is a fixed
/// template; its zero-mean normalised cross-correlation with the reference (sampled
/// bilinearly at `shift`'s fraction of a pixel, edges clamped) climbs one-pixel steps to its
/// maximum, at most MATCH_REACH of the patch from `shift` (beyond which it is another peak).
/// None for a patch without texture.
fn climb_shift(
    render: &Luma,
    reference: &Luma,
    ax: i64,
    ay: i64,
    pw: usize,
    ph: usize,
    shift: [f64; 2],
) -> Option<[f64; 2]> {
    let (t, norm) = template(render, ax, ay, pw, ph);
    if norm < 1e-9 {
        return None;
    }
    let reach = (pw.min(ph) as f64 * MATCH_REACH).floor() as i64;
    // The reference around the patch at `shift`, reach pixels each side, sampled once: every
    // shift the climb tries is `shift` moved by whole pixels.
    let (w, h) = (i64::from(reference.width), i64::from(reference.height));
    let v = |x: i64, y: i64| reference.data[(y.clamp(0, h - 1) * w + x.clamp(0, w - 1)) as usize];
    let (x0, y0) = (ax as f64 + shift[0], ay as f64 + shift[1]);
    let (fx, fy) = (x0.floor(), y0.floor());
    let (u, s) = (x0 - fx, y0 - fy);
    let (ix, iy) = (fx as i64 - reach, fy as i64 - reach);
    let (ww, wh) = (pw + 2 * reach as usize, ph + 2 * reach as usize);
    let mut window = Vec::with_capacity(ww * wh);
    for y in 0..wh as i64 {
        for x in 0..ww as i64 {
            let (px, py) = (ix + x, iy + y);
            window.push(
                v(px, py) * (1.0 - u) * (1.0 - s)
                    + v(px + 1, py) * u * (1.0 - s)
                    + v(px, py + 1) * (1.0 - u) * s
                    + v(px + 1, py + 1) * u * s,
            );
        }
    }
    // Zero-mean normalised cross-correlation of the template with the window at a step.
    let score = |dx: i64, dy: i64| {
        let at = |x: usize, y: usize| {
            window[(y + (dy + reach) as usize) * ww + x + (dx + reach) as usize]
        };
        let mut sum = 0.0;
        for y in 0..ph {
            for x in 0..pw {
                sum += at(x, y);
            }
        }
        let mean = sum / (pw * ph) as f64;
        let (mut dot, mut bb) = (0.0, 0.0);
        for y in 0..ph {
            for x in 0..pw {
                let c = at(x, y) - mean;
                dot += t[y * pw + x] * c;
                bb += c * c;
            }
        }
        let den = norm * bb.sqrt();
        if den > 1e-12 { dot / den } else { 0.0 }
    };
    let mut at = (0i64, 0i64);
    let mut best = score(0, 0);
    loop {
        let mut step = None;
        for (dx, dy) in [
            (-1, 0),
            (1, 0),
            (0, -1),
            (0, 1),
            (-1, -1),
            (1, -1),
            (-1, 1),
            (1, 1),
        ] {
            let s = (at.0 + dx, at.1 + dy);
            if s.0.abs() > reach || s.1.abs() > reach {
                continue;
            }
            let v = score(s.0, s.1);
            if v > best && step.is_none_or(|(b, _)| v > b) {
                step = Some((v, s));
            }
        }
        match step {
            Some((v, s)) => {
                best = v;
                at = s;
            }
            None => break,
        }
    }
    Some([shift[0] + at.0 as f64, shift[1] + at.1 as f64])
}

/// Block matching at one resolution, as [`block_match`] describes it.
fn match_level(render: &Luma, reference: &Luma, cols: u32, rows: u32) -> Vec<BlockMatch> {
    let coarse = coarse_shift(render, reference);
    let offset = [coarse[0].round(), coarse[1].round()];
    let (cols, rows) = (cols.max(1), rows.max(1));
    let cell_w = render.width.div_ceil(cols);
    let cell_h = render.height.div_ceil(rows);
    let fit = |cell: u32, extent: u32| {
        let p = pow2_at_least(cell);
        if p as u32 <= extent || p <= 2 {
            p
        } else {
            p / 2
        }
    };
    let (pw, ph) = (fit(cell_w, render.width), fit(cell_h, render.height));
    let mut out = Vec::with_capacity((cols * rows) as usize);
    for row in 0..rows {
        for col in 0..cols {
            let x0 = f64::from(col * render.width / cols);
            let x1 = f64::from((col + 1) * render.width / cols);
            let y0 = f64::from(row * render.height / rows);
            let y1 = f64::from((row + 1) * render.height / rows);
            let (ax, ay) = patch_origin(render, (x0 + x1) / 2.0, (y0 + y1) / 2.0, pw, ph);
            let center = [ax as f64 + pw as f64 / 2.0, ay as f64 + ph as f64 / 2.0];
            let (shift, response) = match_patch(render, reference, ax, ay, pw, ph, offset);
            out.push(BlockMatch {
                cell: [col, row],
                center,
                shift,
                response,
            });
        }
    }
    out
}

/// A similarity transform from render to reference pixels: reference = scale * R(rotation) *
/// (render - centre) + centre + shift, the centre being the image centre.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Similarity {
    /// Where the reference shows the render's image centre, relative to it, in pixels.
    pub shift: [f64; 2],
    /// Reference size over render size of the same content.
    pub scale: f64,
    /// Rotation in degrees, positive clockwise on screen (y down).
    pub rotation_deg: f64,
}

/// The similarity transform best fitting the block matches: least squares weighted by each
/// match's response, refined by iteratively reweighted least squares with Cauchy weights whose
/// scale is the matches' median residual, so a few wrong matches barely pull it.
pub fn fit_similarity(matches: &[BlockMatch], width: u32, height: u32) -> Similarity {
    let (cx, cy) = (f64::from(width) / 2.0, f64::from(height) / 2.0);
    let mut weights: Vec<f64> = matches.iter().map(|m| m.response.max(0.0)).collect();
    let mut params = [1.0, 0.0, 0.0, 0.0];
    for _ in 0..10 {
        // Normal equations for q = [a -b; b a] p + t.
        let mut ata = [[0.0f64; 4]; 4];
        let mut atb = [0.0f64; 4];
        for (m, w) in matches.iter().zip(&weights) {
            let (px, py) = (m.center[0] - cx, m.center[1] - cy);
            let (qx, qy) = (px + m.shift[0], py + m.shift[1]);
            for (row, q) in [([px, -py, 1.0, 0.0], qx), ([py, px, 0.0, 1.0], qy)] {
                for i in 0..4 {
                    atb[i] += w * row[i] * q;
                    for j in 0..4 {
                        ata[i][j] += w * row[i] * row[j];
                    }
                }
            }
        }
        if let Some(solved) = solve4(ata, atb) {
            params = solved;
        }
        let residuals: Vec<f64> = matches
            .iter()
            .map(|m| {
                let (px, py) = (m.center[0] - cx, m.center[1] - cy);
                let (a, b, tx, ty) = (params[0], params[1], params[2], params[3]);
                let ex = a * px - b * py + tx - (px + m.shift[0]);
                let ey = b * px + a * py + ty - (py + m.shift[1]);
                (ex * ex + ey * ey).sqrt()
            })
            .collect();
        let mut sorted = residuals.clone();
        sorted.sort_by(f64::total_cmp);
        let scale = sorted
            .get(sorted.len() / 2)
            .copied()
            .unwrap_or(0.0)
            .max(1e-3);
        for ((w, m), r) in weights.iter_mut().zip(matches).zip(&residuals) {
            *w = m.response.max(0.0) / (1.0 + (r / scale).powi(2));
        }
    }
    let (a, b) = (params[0], params[1]);
    Similarity {
        shift: [params[2], params[3]],
        scale: (a * a + b * b).sqrt(),
        rotation_deg: b.atan2(a).to_degrees(),
    }
}

impl Similarity {
    /// Where the reference shows render pixel `p`.
    pub fn apply(&self, p: [f64; 2], width: u32, height: u32) -> [f64; 2] {
        let (cx, cy) = (f64::from(width) / 2.0, f64::from(height) / 2.0);
        let (s, c) = self.rotation_deg.to_radians().sin_cos();
        let (dx, dy) = (p[0] - cx, p[1] - cy);
        [
            self.scale * (c * dx - s * dy) + cx + self.shift[0],
            self.scale * (s * dx + c * dy) + cy + self.shift[1],
        ]
    }
}

/// The reference resampled (bilinear, edges clamped) so that its pixel p shows what the
/// reference shows at `t`(p): with `t` right, it lines up with the render.
fn warp(reference: &Luma, t: &Similarity) -> Luma {
    let (w, h) = (reference.width, reference.height);
    let v = |x: i64, y: i64| {
        reference.data
            [(y.clamp(0, i64::from(h) - 1) * i64::from(w) + x.clamp(0, i64::from(w) - 1)) as usize]
    };
    let mut data = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            // Pixel centres: sample at the reference point of this pixel's centre.
            let q = t.apply([f64::from(x) + 0.5, f64::from(y) + 0.5], w, h);
            let (fx, fy) = (q[0] - 0.5, q[1] - 0.5);
            let (x0, y0) = (fx.floor(), fy.floor());
            let (ax, ay) = (fx - x0, fy - y0);
            let (x0, y0) = (x0 as i64, y0 as i64);
            data.push(
                v(x0, y0) * (1.0 - ax) * (1.0 - ay)
                    + v(x0 + 1, y0) * ax * (1.0 - ay)
                    + v(x0, y0 + 1) * (1.0 - ax) * ay
                    + v(x0 + 1, y0 + 1) * ax * ay,
            );
        }
    }
    Luma {
        width: w,
        height: h,
        data,
    }
}

/// The similarity between a render and a reference of the same size: [`fit_similarity`] to the
/// `cols` x `rows` block matches, then refined twice by matching the render against the
/// reference warped by the estimate so far (the residual is small, where the correlation peak is
/// most accurate) and fitting the composed correspondences again.
pub fn estimate_similarity(render: &Luma, reference: &Luma, cols: u32, rows: u32) -> Similarity {
    refine_similarity(
        &block_match(render, reference, cols, rows),
        render,
        reference,
        cols,
        rows,
    )
}

/// [`estimate_similarity`] from block matches already made.
fn refine_similarity(
    matches: &[BlockMatch],
    render: &Luma,
    reference: &Luma,
    cols: u32,
    rows: u32,
) -> Similarity {
    let (w, h) = (render.width, render.height);
    let mut estimate = fit_similarity(matches, w, h);
    for _ in 0..2 {
        let warped = warp(reference, &estimate);
        let matches: Vec<BlockMatch> = block_match(render, &warped, cols, rows)
            .into_iter()
            .map(|m| {
                let q = estimate.apply([m.center[0] + m.shift[0], m.center[1] + m.shift[1]], w, h);
                BlockMatch {
                    shift: [q[0] - m.center[0], q[1] - m.center[1]],
                    ..m
                }
            })
            .collect();
        estimate = fit_similarity(&matches, w, h);
    }
    estimate
}

/// Gaussian elimination with partial pivoting of a 4x4 system.
fn solve4(mut m: [[f64; 4]; 4], mut v: [f64; 4]) -> Option<[f64; 4]> {
    for col in 0..4 {
        let pivot = (col..4).max_by(|&a, &b| m[a][col].abs().total_cmp(&m[b][col].abs()))?;
        if m[pivot][col].abs() < 1e-12 {
            return None;
        }
        m.swap(col, pivot);
        v.swap(col, pivot);
        for row in col + 1..4 {
            let f = m[row][col] / m[col][col];
            for k in col..4 {
                m[row][k] -= f * m[col][k];
            }
            v[row] -= f * v[col];
        }
    }
    let mut x = [0.0; 4];
    for row in (0..4).rev() {
        let s: f64 = (row + 1..4).map(|k| m[row][k] * x[k]).sum();
        x[row] = (v[row] - s) / m[row][row];
    }
    Some(x)
}

// --------------------------------------------------------------------------- //
// Edges and edge distance
// --------------------------------------------------------------------------- //

/// Edge pixels: Sobel gradient magnitude thinned to one-pixel ridges (non-maximum suppression
/// along the gradient direction), kept above the Otsu threshold of the ridge magnitudes, so the
/// threshold comes from the image itself. Row-major.
pub fn edges(img: &Luma) -> Vec<bool> {
    let (w, h) = (img.width as i64, img.height as i64);
    let v = |x: i64, y: i64| img.data[(y.clamp(0, h - 1) * w + x.clamp(0, w - 1)) as usize];
    let mut gx = vec![0.0; (w * h) as usize];
    let mut gy = vec![0.0; (w * h) as usize];
    let mut mag = vec![0.0; (w * h) as usize];
    for y in 0..h {
        for x in 0..w {
            let sx = v(x + 1, y - 1) + 2.0 * v(x + 1, y) + v(x + 1, y + 1)
                - v(x - 1, y - 1)
                - 2.0 * v(x - 1, y)
                - v(x - 1, y + 1);
            let sy = v(x - 1, y + 1) + 2.0 * v(x, y + 1) + v(x + 1, y + 1)
                - v(x - 1, y - 1)
                - 2.0 * v(x, y - 1)
                - v(x + 1, y - 1);
            let i = (y * w + x) as usize;
            gx[i] = sx;
            gy[i] = sy;
            mag[i] = (sx * sx + sy * sy).sqrt();
        }
    }
    let m = |x: i64, y: i64| {
        if x < 0 || y < 0 || x >= w || y >= h {
            0.0
        } else {
            mag[(y * w + x) as usize]
        }
    };
    let mut ridge = vec![0.0; (w * h) as usize];
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) as usize;
            if mag[i] <= 0.0 {
                continue;
            }
            // Quantise the gradient direction to 0, 45, 90 or 135 degrees (tan 22.5 deg =
            // sqrt(2) - 1).
            let (ax, ay) = (gx[i].abs(), gy[i].abs());
            let tan = std::f64::consts::SQRT_2 - 1.0;
            let (dx, dy) = if ay <= ax * tan {
                (1, 0)
            } else if ax <= ay * tan {
                (0, 1)
            } else if (gx[i] > 0.0) == (gy[i] > 0.0) {
                (1, 1)
            } else {
                (-1, 1)
            };
            if mag[i] >= m(x + dx, y + dy) && mag[i] > m(x - dx, y - dy) {
                ridge[i] = mag[i];
            }
        }
    }
    let max = ridge.iter().copied().fold(0.0, f64::max);
    if max <= 0.0 {
        return vec![false; (w * h) as usize];
    }
    // Otsu over a 256-bin histogram of the ridge magnitudes.
    let mut hist = [0u64; 256];
    for &r in ridge.iter().filter(|r| **r > 0.0) {
        hist[((r / max * 255.0) as usize).min(255)] += 1;
    }
    let total: u64 = hist.iter().sum();
    let sum_all: f64 = hist
        .iter()
        .enumerate()
        .map(|(i, c)| i as f64 * *c as f64)
        .sum();
    let (mut w0, mut sum0, mut best, mut threshold) = (0u64, 0.0, -1.0, 0usize);
    for (t, count) in hist.iter().enumerate() {
        w0 += count;
        if w0 == 0 || w0 == total {
            continue;
        }
        sum0 += t as f64 * *count as f64;
        let w1 = total - w0;
        let (m0, m1) = (sum0 / w0 as f64, (sum_all - sum0) / w1 as f64);
        let between = w0 as f64 * w1 as f64 * (m0 - m1).powi(2);
        if between > best {
            best = between;
            threshold = t;
        }
    }
    ridge
        .iter()
        .map(|r| *r > 0.0 && ((r / max * 255.0) as usize).min(255) > threshold)
        .collect()
}

/// Exact Euclidean distance in pixels from every pixel to the nearest `true` one (Felzenszwalb
/// and Huttenlocher's two-pass transform); infinite everywhere when there is none.
pub fn distance_to(mask: &[bool], width: u32, height: u32) -> Vec<f64> {
    let (w, h) = (width as usize, height as usize);
    let inf = f64::INFINITY;
    let mut d: Vec<f64> = mask.iter().map(|m| if *m { 0.0 } else { inf }).collect();
    let mut line = vec![0.0; w.max(h)];
    let mut out = vec![0.0; w.max(h)];
    for x in 0..w {
        for y in 0..h {
            line[y] = d[y * w + x];
        }
        edt_1d(&line[..h], &mut out[..h]);
        for y in 0..h {
            d[y * w + x] = out[y];
        }
    }
    for y in 0..h {
        line[..w].copy_from_slice(&d[y * w..(y + 1) * w]);
        edt_1d(&line[..w], &mut out[..w]);
        d[y * w..(y + 1) * w].copy_from_slice(&out[..w]);
    }
    d.iter().map(|v| v.sqrt()).collect()
}

/// 1D squared distance transform of the sampled function f (lower envelope of parabolas over
/// its finite samples).
fn edt_1d(f: &[f64], out: &mut [f64]) {
    let n = f.len();
    let Some(first) = f.iter().position(|x| x.is_finite()) else {
        out.fill(f64::INFINITY);
        return;
    };
    let mut v = vec![0usize; n];
    let mut z = vec![0.0f64; n + 1];
    let mut k = 0usize;
    v[0] = first;
    z[0] = f64::NEG_INFINITY;
    z[1] = f64::INFINITY;
    let meet = |q: usize, p: usize| {
        ((f[q] + (q * q) as f64) - (f[p] + (p * p) as f64)) / (2.0 * (q as f64 - p as f64))
    };
    for (q, value) in f.iter().enumerate().skip(first + 1) {
        if !value.is_finite() {
            continue;
        }
        let mut s = meet(q, v[k]);
        while s <= z[k] {
            k -= 1;
            s = meet(q, v[k]);
        }
        k += 1;
        v[k] = q;
        z[k] = s;
        z[k + 1] = f64::INFINITY;
    }
    let mut k = 0;
    for (q, o) in out.iter_mut().enumerate() {
        while z[k + 1] < q as f64 {
            k += 1;
        }
        let p = v[k];
        *o = (q as f64 - p as f64).powi(2) + f[p];
    }
}

/// Mean distance and fraction within one pixel from the edges of `a` in [x0, y0, x1, y1)
/// to the nearest edge of `b`; None when `a` has no edge there or `b` none at all.
fn edge_stats(a: &[bool], b_distance: &[f64], width: u32, rect: [u32; 4]) -> Option<(f64, f64)> {
    let (mut sum, mut hits, mut n) = (0.0, 0u64, 0u64);
    for y in rect[1]..rect[3] {
        for x in rect[0]..rect[2] {
            let i = (y * width + x) as usize;
            if a[i] && b_distance[i].is_finite() {
                sum += b_distance[i];
                hits += u64::from(b_distance[i] <= 1.0);
                n += 1;
            }
        }
    }
    (n > 0).then(|| (sum / n as f64, hits as f64 / n as f64))
}

/// Symmetric chamfer distance in pixels and overlap, averaged both ways. A one-sided
/// region still has a distance, but overlap requires edges on both sides.
fn edge_metrics(maps: &EdgeMaps, width: u32, rect: [u32; 4]) -> (Option<f64>, Option<f64>) {
    let a = edge_stats(&maps.render, &maps.reference_distance, width, rect);
    let b = edge_stats(&maps.reference, &maps.render_distance, width, rect);
    match (a, b) {
        (Some((a, x)), Some((b, y))) => (Some((a + b) / 2.0), Some((x + y) / 2.0)),
        (one, other) => (one.or(other).map(|(d, _)| d), None),
    }
}

struct EdgeMaps {
    render: Vec<bool>,
    reference: Vec<bool>,
    render_distance: Vec<f64>,
    reference_distance: Vec<f64>,
}

// --------------------------------------------------------------------------- //
// The comparison
// --------------------------------------------------------------------------- //

/// One cell of the comparison grid.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RegionComparison {
    /// [column, row], from the top-left.
    pub cell: [u32; 2],
    /// Where the reference shows this cell's content, relative to the render, in pixels.
    pub shift: [f64; 2],
    /// Mean luma of the render's cell minus the reference's, -1..1.
    pub luma_diff: f64,
    /// Edge distance in pixels within the cell; None when neither image has an edge there.
    pub edge_distance: Option<f64>,
}

/// A render compared with a reference of the same size.
#[derive(Debug, Clone, PartialEq)]
pub struct Comparison {
    pub transform: Similarity,
    /// Edge distance in pixels over the whole image; None when neither has an edge.
    pub edge_distance: Option<f64>,
    pub luma_mean: [f64; 2],
    /// Mean R, G, B (0..1) of the render, then the reference.
    pub rgb_mean: [[f64; 3]; 2],
    /// The grid's cells in row-major order.
    pub regions: Vec<RegionComparison>,
    /// Cues from the same block matches, edge maps and fitted pixels.
    pub guide: Guide,
}

fn cell_rect([col, row]: [u32; 2], w: u32, h: u32, grid: u32) -> [u32; 4] {
    [
        col * w / grid,
        row * h / grid,
        (col + 1) * w / grid,
        (row + 1) * h / grid,
    ]
}

/// Compares a render with a reference of the same size on a `grid` x `grid` grid: block
/// matching ([`block_match`]) and the similarity ([`estimate_similarity`]), edge
/// distances ([`edges`], [`distance_to`]) over the image and per cell, and mean luma and colour.
pub fn compare(render: &RgbImage, reference: &RgbImage, grid: u32) -> Comparison {
    let (w, h) = render.dimensions();
    let grid = grid.max(1);
    assert_eq!(
        reference.dimensions(),
        (w, h),
        "compare needs images of the same size"
    );
    let (lr, lf) = (Luma::from_rgb8(render), Luma::from_rgb8(reference));
    let (matches, transform) = if w == 0 || h == 0 {
        (Vec::new(), fit_similarity(&[], w, h))
    } else {
        let matches = block_match(&lr, &lf, grid, grid);
        let transform = refine_similarity(&matches, &lr, &lf, grid, grid);
        (matches, transform)
    };
    let (er, ef) = (edges(&lr), edges(&lf));
    let maps = EdgeMaps {
        render_distance: distance_to(&er, w, h),
        reference_distance: distance_to(&ef, w, h),
        render: er,
        reference: ef,
    };
    let mean = |l: &Luma, rect: [u32; 4]| {
        let (mut s, mut n) = (0.0, 0.0);
        for y in rect[1]..rect[3] {
            for x in rect[0]..rect[2] {
                s += l.data[(y * w + x) as usize];
                n += 1.0;
            }
        }
        if n > 0.0 { s / n } else { 0.0 }
    };
    let whole = [0, 0, w, h];
    let regions = matches
        .iter()
        .map(|m| {
            let rect = cell_rect(m.cell, w, h, grid);
            RegionComparison {
                cell: m.cell,
                shift: m.shift,
                luma_diff: mean(&lr, rect) - mean(&lf, rect),
                edge_distance: edge_metrics(&maps, w, rect).0,
            }
        })
        .collect();
    let (edge_distance, overlap) = edge_metrics(&maps, w, whole);
    // On constant grey, roundoff alone can give Sobel a nonzero maximum. Never
    // treat these edges as evidence for alignment, even if they overlap exactly.
    let varies = |l: &Luma| l.data.windows(2).any(|p| (p[0] - p[1]).abs() > 1e-9);
    let overlap = overlap.filter(|_| varies(&lr) && varies(&lf));
    let (guide, rgb_mean) = guide::measure(render, reference, grid, &matches, transform, overlap);
    Comparison {
        transform,
        edge_distance,
        luma_mean: [mean(&lr, whole), mean(&lf, whole)],
        rgb_mean,
        regions,
        guide,
    }
}

// --------------------------------------------------------------------------- //
// The composite
// --------------------------------------------------------------------------- //

/// Colour of the render's edges in the difference panel.
pub const RENDER_EDGE_COLOR: [u8; 3] = [64, 255, 64];
/// Colour of the reference's edges in the difference panel.
pub const REFERENCE_EDGE_COLOR: [u8; 3] = [255, 255, 255];

/// The difference panel: the signed luma difference render - reference as a heat map (red
/// where the render is brighter, blue where it is darker, black where they agree; intensity
/// sqrt(|difference|) so small differences show), the reference's edges drawn white and the
/// render's green over them.
pub fn difference_panel(render: &RgbImage, reference: &RgbImage) -> RgbImage {
    let (w, h) = render.dimensions();
    let (lr, lf) = (Luma::from_rgb8(render), Luma::from_rgb8(reference));
    let (er, ef) = (edges(&lr), edges(&lf));
    RgbImage::from_fn(w, h, |x, y| {
        let i = (y * w + x) as usize;
        if er[i] {
            return image::Rgb(RENDER_EDGE_COLOR);
        }
        if ef[i] {
            return image::Rgb(REFERENCE_EDGE_COLOR);
        }
        let d = lr.data[i] - lf.data[i];
        let v = (d.abs().sqrt() * 255.0).round().clamp(0.0, 255.0) as u8;
        if d >= 0.0 {
            image::Rgb([v, 0, 0])
        } else {
            image::Rgb([0, 0, v])
        }
    })
}

/// The composite a model looks at: render | reference | difference, labelled, laid out in a row
/// or a column, whichever shows the panels larger within MODEL_IMAGE_MAX_EDGE on the long side.
pub fn comparison_composite(render: &RgbImage, reference: &RgbImage) -> Result<RgbImage, String> {
    let (w, h) = render.dimensions();
    let border = 2u32;
    let edge = f64::from(crate::MODEL_IMAGE_MAX_EDGE);
    let row_scale = (edge / f64::from(3 * w + 4 * border)).min(edge / f64::from(h + 2 * border));
    let col_scale = (edge / f64::from(w + 2 * border)).min(edge / f64::from(3 * h + 4 * border));
    // The layout that shows the panels larger; a row when both show them at full size.
    let (row_scale, col_scale) = (row_scale.min(1.0), col_scale.min(1.0));
    let (cols, scale) = if row_scale >= col_scale {
        (3, row_scale)
    } else {
        (1, col_scale)
    };
    let (pw, ph) = (
        ((f64::from(w) * scale).floor() as u32).max(1),
        ((f64::from(h) * scale).floor() as u32).max(1),
    );
    let small = |img: &RgbImage| {
        if (pw, ph) == img.dimensions() {
            img.clone()
        } else {
            imageops::resize(img, pw, ph, imageops::FilterType::Triangle)
        }
    };
    let (r, f) = (small(render), small(reference));
    let diff = difference_panel(&r, &f);
    let tiles = [(r, "render"), (f, "reference"), (diff, "difference")]
        .into_iter()
        .map(|(img, label)| crate::RgbTile {
            width: img.width(),
            height: img.height(),
            rgb: img.into_raw(),
            frame: 0,
            label: Some(label.to_string()),
        })
        .collect();
    let options = crate::ContactSheetOptions {
        cols,
        border,
        cell: Some((pw, ph)),
        label_position: crate::LabelPosition::Over,
        ..crate::ContactSheetOptions::default()
    };
    crate::contact_sheet::compose_contact_sheet_image(tiles, &options)
}

// --------------------------------------------------------------------------- //
// A render against a reference file
// --------------------------------------------------------------------------- //

/// A render compared with a reference image file: how the reference was fitted to the render,
/// the comparison on a 4 x 4 grid, and optionally the composite.
#[derive(Debug, Clone)]
pub struct ReferenceComparison {
    pub fit: ReferenceFit,
    pub comparison: Comparison,
    /// Render / reference fine detail at the coarser native resolution,
    /// only when significant. Comparing an upscaled target would bias it.
    pub detail8: Option<[f64; 2]>,
    pub composite: Option<RgbImage>,
}

/// The grid of a reference comparison: 4 x 4 cells.
pub const REFERENCE_GRID: u32 = 4;

/// Reads a PNG or JPEG reference (any file name), over black where it has alpha.
pub fn read_reference(path: &std::path::Path) -> Result<RgbImage, String> {
    let img = image::ImageReader::open(path)
        .and_then(|reader| reader.with_guessed_format())
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?
        .decode()
        .map_err(|e| format!("cannot decode {}: {e}", path.display()))?;
    Ok(over_black(&img.to_rgba8()))
}

/// RGB of RGBA pixels composited over black.
fn over_black(rgba: &image::RgbaImage) -> RgbImage {
    RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let [r, g, b, a] = rgba.get_pixel(x, y).0;
        let over = |c: u8| ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
        image::Rgb([over(r), over(g), over(b)])
    })
}

/// A render's top-down RGBA8 pixels (over black when `alpha`, else their RGB) compared with the
/// reference file at `reference`, fitted to the render's size ([`fit_reference`]).
pub fn compare_with_reference(
    width: u32,
    height: u32,
    rgba: &[u8],
    alpha: bool,
    reference: &std::path::Path,
    composite: bool,
) -> Result<ReferenceComparison, String> {
    let pixels = image::RgbaImage::from_raw(width, height, rgba.to_vec()).ok_or_else(|| {
        format!(
            "RGBA buffer has {} bytes for a {width}x{height} image",
            rgba.len()
        )
    })?;
    let render = if alpha {
        over_black(&pixels)
    } else {
        RgbImage::from_fn(width, height, |x, y| {
            let [r, g, b, _] = pixels.get_pixel(x, y).0;
            image::Rgb([r, g, b])
        })
    };
    let source = read_reference(reference)?;
    let (fitted, fit) = fit_reference(&source, width, height);
    let mut comparison = compare(&render, &fitted, REFERENCE_GRID);
    let g = &mut comparison.guide;
    // Grain can coexist with a coherent lighting error. Check for twice
    // the detail energy even when it isn't the dominant residual.
    let fine = g.residual == Residual::Fine;
    let [x, y, cw, ch] = fit.crop;
    let enough_pixels = width.min(height).min(cw).min(ch) >= 16;
    let check_detail = !fit.aspect_differs
        && enough_pixels
        && (fine
            || (g.residual != Residual::Same
                && matches!(g.geometry, Geometry::Aligned | Geometry::Offset)));
    // Compare at the coarser resolution: upsampling the target blurs
    // contrast. Share the downsample with the fine-detail check.
    let check_contrast =
        enough_pixels && g.geometry == Geometry::Aligned && !fine && g.residual != Residual::Same;
    let small = (fit.scale > 1.0 && (check_detail || check_contrast))
        .then(|| imageops::resize(&render, cw, ch, imageops::FilterType::Triangle));
    if fit.scale > 1.0 {
        g.contrast_x = if check_contrast && let Some(small) = &small {
            let crop = fit
                .aspect_differs
                .then(|| imageops::crop_imm(&source, x, y, cw, ch).to_image());
            guide::native_contrast(
                small,
                crop.as_ref().unwrap_or(&source),
                REFERENCE_GRID,
                fit.scale,
            )
        } else {
            None
        };
    }
    let detail8 = if check_detail {
        let [a, b] = if let Some(small) = &small {
            [guide::detail8(small), guide::detail8(&source)]
        } else {
            [guide::detail8(&render), guide::detail8(&fitted)]
        };
        (fine || (a >= 2.0 && a * a > 2.0 * b * b)).then_some([a, b])
    } else {
        None
    };
    Ok(ReferenceComparison {
        fit,
        comparison,
        detail8,
        composite: composite
            .then(|| comparison_composite(&render, &fitted))
            .transpose()?,
    })
}
