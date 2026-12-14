//! ba_imaging::align on synthetic images with a known transform: a continuous pattern of
//! coloured blobs sampled exactly, so the reference differs from the render only by the
//! transform.

use ba_imaging::align::{
    CellPrior, Geometry, Luma, Residual, block_match, compare, comparison_composite, distance_to,
    edges, fit_reference, match_cells,
};
use image::{Rgb, RgbImage};

/// Deterministic blobs: (x, y, radius, colour) over a w x h area, from a fixed LCG.
fn blobs(w: f64, h: f64) -> Vec<(f64, f64, f64, [f64; 3])> {
    let mut state = 0x9e37_79b9_u64;
    let mut next = || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 33) as f64 / (1u64 << 31) as f64
    };
    (0..260)
        .map(|_| {
            (
                next() * w * 1.4 - w * 0.2,
                next() * h * 1.4 - h * 0.2,
                3.0 + next() * 14.0,
                [next(), next(), next()],
            )
        })
        .collect()
}

/// The pattern sampled at the pixel centres of a w x h image, through the map `at` from image
/// pixel to pattern coordinates.
fn sample(
    w: u32,
    h: u32,
    blobs: &[(f64, f64, f64, [f64; 3])],
    at: impl Fn(f64, f64) -> (f64, f64),
) -> RgbImage {
    RgbImage::from_fn(w, h, |x, y| {
        let (px, py) = at(f64::from(x) + 0.5, f64::from(y) + 0.5);
        let mut c = [0.08, 0.08, 0.1];
        for (bx, by, r, col) in blobs {
            let d2 = ((px - bx).powi(2) + (py - by).powi(2)) / (r * r);
            if d2 < 9.0 {
                let a = (-d2).exp();
                for k in 0..3 {
                    c[k] = c[k] * (1.0 - a) + col[k] * a;
                }
            }
        }
        Rgb(c.map(|v| (v * 255.0).round().clamp(0.0, 255.0) as u8))
    })
}

/// Render and a reference showing the render's content moved by the similarity (shift, scale,
/// rotation in degrees clockwise) about the image centre.
fn pair(w: u32, h: u32, shift: [f64; 2], scale: f64, rotation_deg: f64) -> (RgbImage, RgbImage) {
    let b = blobs(f64::from(w), f64::from(h));
    let render = sample(w, h, &b, |x, y| (x, y));
    let (cx, cy) = (f64::from(w) / 2.0, f64::from(h) / 2.0);
    let (s, c) = rotation_deg.to_radians().sin_cos();
    let reference = sample(w, h, &b, |qx, qy| {
        // q = scale * R * (p - centre) + centre + shift  =>  p = R^-1 (q - centre - shift) / scale + centre
        let (dx, dy) = (qx - cx - shift[0], qy - cy - shift[1]);
        (
            (c * dx + s * dy) / scale + cx,
            (-s * dx + c * dy) / scale + cy,
        )
    });
    (render, reference)
}

#[test]
fn known_transforms_are_recovered() {
    // shift (px), scale, rotation (degrees clockwise), on two aspects.
    for (w, h) in [(320, 240), (384, 216)] {
        for (shift, scale, rotation) in [
            ([7.0, -4.0], 1.0, 0.0),
            ([2.3, 1.6], 1.0, 0.0),
            ([20.0, 12.0], 1.0, 0.0),
            ([0.0, 0.0], 1.05, 0.0),
            ([0.0, 0.0], 1.0, 3.0),
            ([5.0, 3.0], 0.95, -2.0),
        ] {
            let (render, reference) = pair(w, h, shift, scale, rotation);
            let comparison = compare(&render, &reference, 4);
            let t = comparison.transform;
            let guide = comparison.guide;
            let case = format!("{w}x{h} shift {shift:?} scale {scale} rotation {rotation}: {t:?}");
            assert_eq!(guide.geometry, Geometry::Offset, "{case} {guide:?}");
            assert_ne!(guide.residual, Residual::Fine, "{case} {guide:?}");
            assert!(guide.edge_overlap.unwrap() < 1.0, "{case} {guide:?}");
            assert!((t.shift[0] - shift[0]).abs() <= 0.1, "{case}");
            assert!((t.shift[1] - shift[1]).abs() <= 0.1, "{case}");
            assert!((t.scale - scale).abs() <= 0.001, "{case}");
            assert!((t.rotation_deg - rotation).abs() <= 0.05, "{case}");
        }
    }
}

#[test]
fn block_matches_report_each_cells_shift() {
    let (render, reference) = pair(320, 240, [6.4, -3.3], 1.0, 0.0);
    let matches = block_match(
        &Luma::from_rgb8(&render),
        &Luma::from_rgb8(&reference),
        4,
        4,
    );
    assert_eq!(matches.len(), 16);
    for (i, m) in matches.iter().enumerate() {
        assert_eq!(m.cell, [i as u32 % 4, i as u32 / 4]);
        assert!(
            (m.shift[0] - 6.4).abs() <= 0.25 && (m.shift[1] + 3.3).abs() <= 0.25,
            "{m:?}"
        );
        assert!(m.response > 0.9, "{m:?}");
        assert!(
            m.center[0] > 0.0 && m.center[0] < 320.0 && m.center[1] < 240.0,
            "{m:?}"
        );
    }
    // A scale shows as shifts growing away from the centre.
    let (render, reference) = pair(320, 240, [0.0, 0.0], 1.1, 0.0);
    let m = block_match(
        &Luma::from_rgb8(&render),
        &Luma::from_rgb8(&reference),
        4,
        4,
    );
    assert!(m[0].shift[0] < -5.0 && m[3].shift[0] > 5.0, "{m:?}");
}

#[test]
fn identical_images_have_no_shift_and_no_distance() {
    let (render, _) = pair(320, 240, [0.0, 0.0], 1.0, 0.0);
    let c = compare(&render, &render, 4);
    assert_eq!(c.guide.geometry, Geometry::Aligned);
    assert_eq!(c.guide.residual, Residual::Same);
    assert_eq!(c.guide.edge_overlap, Some(1.0));
    assert_eq!(c.guide.mae8, 0.0);
    assert!(c.guide.hotspot.is_none());
    let t = c.transform;
    assert!(t.shift[0].abs() < 1e-9 && t.shift[1].abs() < 1e-9, "{t:?}");
    assert!(
        (t.scale - 1.0).abs() < 1e-12 && t.rotation_deg.abs() < 1e-9,
        "{t:?}"
    );
    assert_eq!(c.edge_distance, Some(0.0));
    assert_eq!(c.luma_mean[0], c.luma_mean[1]);
    assert_eq!(c.rgb_mean[0], c.rgb_mean[1]);
    assert_eq!(c.regions.len(), 16);
    for r in &c.regions {
        assert!(r.shift[0].abs() < 1e-9 && r.shift[1].abs() < 1e-9, "{r:?}");
        assert_eq!(r.luma_diff, 0.0, "{r:?}");
        assert!(r.edge_distance.is_none_or(|d| d == 0.0), "{r:?}");
    }
    // A different image is farther: edges apart, luma apart.
    let (_, moved) = pair(320, 240, [9.0, 0.0], 1.0, 0.0);
    let c = compare(&render, &moved, 4);
    assert!(c.edge_distance.unwrap() > 1.0, "{c:?}");
}

// Enough texture for matching and an unclipped range for the photometric corrections.
fn texture() -> RgbImage {
    RgbImage::from_fn(128, 128, |x, y| {
        let n = (x / 8 * 13 + y / 8 * 23 + x * y / 64) % 63;
        Rgb([64 + 2 * n as u8; 3])
    })
}

#[test]
fn a_shifted_smooth_gradient_is_not_a_color_cast() {
    // A translated ramp still correlates almost perfectly with an unshifted
    // window. There are no landmarks from which to infer either pose or tint.
    let ramp = |dx: u32| {
        RgbImage::from_fn(256, 256, |x, y| {
            Rgb([((x + dx) / 2) as u8, (y / 2) as u8, 64])
        })
    };
    let g = compare(&ramp(0), &ramp(20), 4).guide;
    assert_eq!(g.geometry, Geometry::Ambiguous, "{g:?}");
    assert!(g.ev_approx.is_none() && g.cast_rgb8.is_none() && g.contrast_x.is_none());
}

#[test]
fn fitting_a_small_target_does_not_prescribe_a_contrast_change() {
    use ba_imaging::align::compare_with_reference;
    use image::imageops::{FilterType, resize};

    let render = RgbImage::from_fn(256, 256, |x, y| {
        let tile = (x / 6 * 13 + y / 6 * 23 + x * y / 64) % 63;
        Rgb([64 + 2 * tile as u8; 3])
    });
    let path = std::env::temp_dir().join(format!("ba-contrast-{}.png", std::process::id()));
    let mut small = resize(&render, 64, 64, FilterType::Triangle);
    small.save(&path).unwrap();
    let rgba = image::DynamicImage::ImageRgb8(render).into_rgba8();
    let result = compare_with_reference(256, 256, &rgba, false, &path, false).unwrap();
    assert_eq!(result.fit.scale, 4.0);
    let g = result.comparison.guide;
    assert!(g.contrast_x.is_none(), "{g:?}");
    for pixel in small.pixels_mut() {
        pixel.0 = pixel
            .0
            .map(|v| (127.0 + 0.6 * (f64::from(v) - 127.0)).round() as u8);
    }
    small.save(&path).unwrap();
    let result = compare_with_reference(256, 256, &rgba, false, &path, false).unwrap();
    let g = result.comparison.guide;
    assert!(
        g.contrast_x.is_some_and(|x| (x - 0.6).abs() < 0.05),
        "{g:?}"
    );

    // Only the native crop is relevant; unrelated side bars must not
    // change the result.
    let mut wide = RgbImage::new(96, 64);
    image::imageops::replace(&mut wide, &small, 16, 0);
    wide.save(&path).unwrap();
    let cropped = compare_with_reference(256, 256, &rgba, false, &path, false).unwrap();
    std::fs::remove_file(path).unwrap();
    assert_eq!(cropped.fit.crop, [16, 0, 64, 64]);
    assert_eq!(cropped.comparison.guide.contrast_x, g.contrast_x);
}

#[test]
fn a_small_missing_object_is_not_averaged_away() {
    let a = RgbImage::from_pixel(512, 512, Rgb([24; 3]));
    let mut b = a.clone();
    for y in 126..140 {
        for x in 216..230 {
            b.put_pixel(x, y, Rgb([230, 120, 48]));
        }
    }
    let g = compare(&a, &b, 4).guide;
    let [x, y, w, h] = g.hotspot.as_ref().expect("missing object").crop_px;
    assert!(
        (x..x + w).contains(&223) && (y..y + h).contains(&133),
        "{g:?}"
    );
    assert_ne!(g.residual, Residual::Small);
}

#[test]
fn photometric_hints_point_from_render_to_reference_and_reduce_error() {
    let render = texture();
    for (gain, contrast, cast) in [(1.1, 1.15, [10, -2, -10]), (0.85, 0.8, [-10, 2, 10])] {
        let apply = |gain: f64, contrast: f64, rgb: [i16; 3]| {
            RgbImage::from_fn(128, 128, |x, y| {
                let l = f64::from(render.get_pixel(x, y)[0]);
                let v = (126.0 + contrast * (l - 126.0)) * gain;
                Rgb(rgb.map(|c| (v + f64::from(c)).round() as u8))
            })
        };
        let reference = apply(gain, contrast, cast);
        let g = compare(&render, &reference, 4).guide;
        assert_eq!(g.geometry, Geometry::Aligned, "{g:?}");
        let ev = g.ev_approx.unwrap();
        let c = g.contrast_x.unwrap();
        let rgb = g.cast_rgb8.unwrap();
        assert!((ev - gain.log2() * 2.2).abs() < 0.08, "{g:?}");
        assert!((c - contrast).abs() < 0.05, "{g:?}");
        assert!((0..3).all(|i| (rgb[i] - cast[i]).abs() <= 2), "{g:?}");
        let corrected = apply((ev / 2.2).exp2(), c, rgb);
        assert!(
            compare(&corrected, &reference, 4).guide.mae8 < g.mae8 / 3.0,
            "{g:?}"
        );
    }
}

#[test]
fn fine_grain_and_a_local_nearly_equal_luma_color_error_are_distinct() {
    let reference = texture();
    let mut state = 719u32;
    let noisy = RgbImage::from_fn(128, 128, |x, y| {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        let delta = (state >> 27) as i16 - 16;
        Rgb(reference
            .get_pixel(x, y)
            .0
            .map(|v| (i16::from(v) + delta) as u8))
    });
    let g = compare(&noisy, &reference, 4).guide;
    assert_eq!(g.residual, Residual::Fine, "{g:?}");
    assert!(
        g.hotspot.is_none() && g.ev_approx.is_none() && g.contrast_x.is_none(),
        "{g:?}"
    );

    let mut recolored = reference.clone();
    for y in 32..64 {
        for x in 96..128 {
            let p = recolored.get_pixel_mut(x, y);
            p[0] += 60;
            p[1] -= 18;
        }
    }
    let g = compare(&recolored, &reference, 4).guide;
    assert_eq!(g.residual, Residual::Coherent, "{g:?}");
    let hot = g.hotspot.as_ref().unwrap();
    assert_eq!(hot.crop_px, [96, 32, 32, 32]);
    assert_eq!(hot.to_ref_rgb8, [-60, 18, 0]);
    assert_eq!(hot.mae8, 26.0);
    assert!(g.cast_rgb8.is_none() && g.ev_approx.is_none(), "{g:?}");
}

#[test]
fn excess_detail_survives_a_larger_lighting_error_at_different_resolutions() {
    use ba_imaging::align::compare_with_reference;
    use image::imageops::{FilterType, resize};

    let target = texture();
    let path = std::env::temp_dir().join(format!("ba-grain-{}.png", std::process::id()));
    target.save(&path).unwrap();
    let base = resize(&target, 256, 256, FilterType::Lanczos3);
    let mut seed = 71_u32;
    for grain in [false, true] {
        let mut rgba = image::DynamicImage::ImageRgb8(base.clone()).to_rgba8();
        for pixel in rgba.pixels_mut() {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let delta = 12 + if grain { (seed >> 26) as i8 - 32 } else { 0 };
            for channel in &mut pixel.0[..3] {
                *channel = channel.saturating_add_signed(delta);
            }
        }
        let result = compare_with_reference(256, 256, &rgba, false, &path, false).unwrap();
        let guide = result.comparison.guide;
        assert_ne!(guide.residual, Residual::Fine, "{guide:?}");
        assert_eq!(result.detail8.is_some(), grain, "{guide:?}");
        assert!(result.composite.is_none());
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn flat_tiny_and_unrelated_frames_do_not_validate_a_pose() {
    let empty = RgbImage::new(0, 0);
    let g = compare(&empty, &empty, 4).guide;
    assert_eq!(g.residual, Residual::Ambiguous);
    assert!(g.mae8.is_finite());
    let grey = RgbImage::from_pixel(64, 64, Rgb([75; 3]));
    let brighter = RgbImage::from_pixel(64, 64, Rgb([150; 3]));
    let g = compare(&grey, &brighter, 4).guide;
    assert_eq!(g.geometry, Geometry::Flat, "{g:?}");
    assert!((g.ev_approx.unwrap() - 2.2).abs() < 0.01);
    assert!(g.edge_overlap.is_none() && g.contrast_x.is_none());
    for (w, h) in [(1, 1), (3, 5), (65, 47)] {
        let black = RgbImage::new(w, h);
        let white = RgbImage::from_pixel(w, h, Rgb([255; 3]));
        let g = compare(&black, &white, 4).guide;
        assert_eq!(g.geometry, Geometry::Flat, "{g:?}");
        assert_eq!(g.edge_overlap, None);
        assert!(g.ev_approx.is_none() && g.contrast_x.is_none());
        assert_eq!(g.mae8, 255.0);
        assert!(g.hotspot.is_none());
    }
    let other = RgbImage::from_fn(128, 128, |x, y| Rgb([((x ^ y) % 32 * 8) as u8; 3]));
    let g = compare(&texture(), &other, 4).guide;
    assert_eq!(g.geometry, Geometry::Ambiguous, "{g:?}");
    assert!(g.ev_approx.is_none() && g.contrast_x.is_none() && g.cast_rgb8.is_none());
}

#[test]
fn references_of_another_size_or_aspect_are_fitted_to_the_render() {
    let reference = RgbImage::from_fn(400, 300, |x, y| Rgb([(x % 256) as u8, (y % 256) as u8, 0]));
    // Same size: unchanged.
    let (same, fit) = fit_reference(&reference, 400, 300);
    assert_eq!(same, reference);
    assert_eq!(
        (fit.crop, fit.scale, fit.aspect_differs),
        ([0, 0, 400, 300], 1.0, false)
    );
    // Same aspect, other size: scaled, nothing cropped.
    let (half, fit) = fit_reference(&reference, 200, 150);
    assert_eq!(half.dimensions(), (200, 150));
    assert_eq!(
        (fit.crop, fit.scale, fit.aspect_differs),
        ([0, 0, 400, 300], 0.5, false)
    );
    // Wider render: the reference's centred full-width crop of the render's aspect.
    let (wide, fit) = fit_reference(&reference, 320, 180);
    assert_eq!(wide.dimensions(), (320, 180));
    assert_eq!(fit.crop, [0, 37, 400, 225]);
    assert!(
        fit.aspect_differs && (fit.scale - 0.8).abs() < 1e-12,
        "{fit:?}"
    );
    // Taller render: a centred full-height crop.
    let (_, fit) = fit_reference(&reference, 100, 150);
    assert_eq!(fit.crop, [100, 0, 200, 300]);
    assert!(fit.aspect_differs);
}

#[test]
fn comparisons_and_composites_are_deterministic() {
    let (render, reference) = pair(320, 240, [3.3, -1.7], 1.02, 1.0);
    assert_eq!(
        compare(&render, &reference, 4),
        compare(&render, &reference, 4)
    );
    let a = comparison_composite(&render, &reference).unwrap();
    let b = comparison_composite(&render, &reference).unwrap();
    assert_eq!(a, b);
    // Three panels in a row for this aspect, inside the model image cap.
    assert!(
        a.width() >= 3 * 320 && a.height() >= 240,
        "{:?}",
        a.dimensions()
    );
    assert!(a.width().max(a.height()) <= ba_imaging::MODEL_IMAGE_MAX_EDGE);
    // A wide render that would shrink in a row stacks its panels in a column.
    let (wide, wide_ref) = pair(800, 200, [0.0, 0.0], 1.0, 0.0);
    let c = comparison_composite(&wide, &wide_ref).unwrap();
    assert!(
        c.height() >= 3 * 200 && c.width() < 2 * 800,
        "{:?}",
        c.dimensions()
    );
}

#[test]
fn edges_and_distances() {
    // A bright square on black: its outline is the edge set, and distances grow away from it.
    let img = RgbImage::from_fn(64, 64, |x, y| {
        if (16..48).contains(&x) && (16..48).contains(&y) {
            Rgb([255, 255, 255])
        } else {
            Rgb([0, 0, 0])
        }
    });
    let e = edges(&Luma::from_rgb8(&img));
    assert!(e.iter().any(|v| *v));
    assert!(
        !e[32 * 64 + 32] && !e[2 * 64 + 2],
        "no edge inside or far outside"
    );
    let mut one = vec![false; 10 * 5];
    one[2 * 10 + 3] = true;
    let d = distance_to(&one, 10, 5);
    assert_eq!(d[2 * 10 + 3], 0.0);
    assert_eq!(d[2 * 10 + 7], 4.0);
    assert!((d[0] - (13.0f64).sqrt()).abs() < 1e-12);
    assert!(
        distance_to(&[false; 4], 2, 2)
            .iter()
            .all(|v| v.is_infinite())
    );
}

/// Guided matching: with each cell's expected shift a few pixels off a shift far larger than a
/// patch, the match lands on the true shift; matched without the guide from no prior, a patch
/// cannot reach it.
#[test]
fn guided_cells_reach_shifts_beyond_a_patch() {
    let shift = [41.0, -27.0];
    let (render, reference) = pair(256, 256, shift, 1.0, 0.0);
    let (a, b) = (Luma::from_rgb8(&render), Luma::from_rgb8(&reference));
    let cells: Vec<CellPrior> = (0..4)
        .flat_map(|row| (0..4).map(move |col| (col, row)))
        .map(|(col, row)| CellPrior {
            cell: [col, row],
            center: [32.0 + 64.0 * f64::from(col), 32.0 + 64.0 * f64::from(row)],
            shift: [shift[0] - 5.0, shift[1] + 4.0],
        })
        .collect();
    for m in match_cells(&a, &b, &cells, 32) {
        // Cells whose reference patch runs off the image edge have nothing to match there.
        let inside = (0..2).all(|k| {
            let to = m.center[k] + shift[k];
            (16.0..=240.0).contains(&to)
        });
        if inside {
            assert!(
                (m.shift[0] - shift[0]).abs() < 0.25 && (m.shift[1] - shift[1]).abs() < 0.25,
                "{m:?}"
            );
        }
    }
    let unguided: Vec<CellPrior> = cells
        .iter()
        .map(|c| CellPrior {
            shift: [0.0, 0.0],
            ..*c
        })
        .collect();
    let reached = match_cells(&a, &b, &unguided, 32)
        .iter()
        .filter(|m| (m.shift[0] - shift[0]).abs() < 0.25 && (m.shift[1] - shift[1]).abs() < 0.25)
        .count();
    assert_eq!(reached, 0);
}
