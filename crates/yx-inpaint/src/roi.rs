//! Region-of-interest extraction, resampling and re-compositing.
//!
//! # Why ROI at all
//!
//! Running a neural network over a whole 1080p/4K frame is unusable on a
//! low-end CPU — cost grows with pixel count, and a logo is typically a tiny
//! fraction of the frame. So the pipeline:
//!
//! 1. finds the mask's bounding box,
//! 2. pads it for context (the model needs to see *around* the hole),
//! 3. downscales that ROI to the model's working resolution,
//! 4. infers,
//! 5. upscales the result and blends it back into the full-resolution frame.
//!
//! The full frame is never inferred, and the output keeps the source
//! resolution.

use std::cmp::{max, min};

/// A rectangle in full-frame pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Roi {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Roi {
    pub fn area(&self) -> u64 {
        self.w as u64 * self.h as u64
    }
    pub fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }
}

/// A ROI plus the resolution it will actually be inferred at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoiPlan {
    /// Region in full-frame coordinates.
    pub roi: Roi,
    /// Size handed to the model (<= `roi`, and <= the policy's max edge).
    pub infer_w: u32,
    pub infer_h: u32,
}

impl RoiPlan {
    /// True when the ROI had to be shrunk, so the result comes back smaller and
    /// must be upscaled before compositing.
    pub fn was_downscaled(&self) -> bool {
        self.infer_w != self.roi.w || self.infer_h != self.roi.h
    }
}

/// Bounding box of every non-zero mask pixel. `None` for an empty mask, which
/// the caller treats as "nothing to do this frame".
pub fn mask_bounds(mask: &[u8], w: u32, h: u32) -> Option<(u32, u32, u32, u32)> {
    let (w, h) = (w as usize, h as usize);
    if mask.len() < w * h {
        return None;
    }
    let mut min_x = usize::MAX;
    let mut min_y = usize::MAX;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut found = false;
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            if mask[row + x] != 0 {
                if x < min_x {
                    min_x = x;
                }
                if x > max_x {
                    max_x = x;
                }
                if y < min_y {
                    min_y = y;
                }
                if y > max_y {
                    max_y = y;
                }
                found = true;
            }
        }
    }
    found.then_some((min_x as u32, min_y as u32, max_x as u32, max_y as u32))
}

/// Build the padded, clamped, resolution-adjusted plan for a mask.
///
/// `padding` is context in full-frame pixels; `max_edge` caps the inference
/// resolution; `align` rounds inference dimensions to the model's preferred
/// multiple.
pub fn plan(
    mask: &[u8],
    frame_w: u32,
    frame_h: u32,
    padding: u32,
    max_edge: u32,
    align: u32,
) -> Option<RoiPlan> {
    let (x0, y0, x1, y1) = mask_bounds(mask, frame_w, frame_h)?;
    if frame_w == 0 || frame_h == 0 {
        return None;
    }

    // Pad, then clamp into the frame. Padding is what gives the model
    // surrounding context — without it the reconstruction has nothing to
    // extrapolate from and produces smears.
    let rx0 = x0.saturating_sub(padding);
    let ry0 = y0.saturating_sub(padding);
    let rx1 = min(x1.saturating_add(padding), frame_w - 1);
    let ry1 = min(y1.saturating_add(padding), frame_h - 1);
    let roi = Roi {
        x: rx0,
        y: ry0,
        w: rx1 - rx0 + 1,
        h: ry1 - ry0 + 1,
    };
    if roi.is_empty() {
        return None;
    }

    let (infer_w, infer_h) = infer_size(roi.w, roi.h, max_edge, align);
    Some(RoiPlan {
        roi,
        infer_w,
        infer_h,
    })
}

/// Shrink (never grow) to `max_edge`, then round to `align`.
fn infer_size(w: u32, h: u32, max_edge: u32, align: u32) -> (u32, u32) {
    let longest = max(w, h);
    if longest <= max_edge || max_edge == 0 {
        return (align_down(w, align), align_down(h, align));
    }
    // Integer-preserving scale in 1/1000 units avoids float drift.
    let scale = (max_edge as u64 * 1000) / longest as u64;
    let sw = ((w as u64 * scale) / 1000).max(1) as u32;
    let sh = ((h as u64 * scale) / 1000).max(1) as u32;
    (align_down(sw, align).max(1), align_down(sh, align).max(1))
}

fn align_down(v: u32, align: u32) -> u32 {
    if align <= 1 {
        return v.max(1);
    }
    (v / align * align).max(align)
}

/// Copy the ROI's RGB pixels out of a full frame.
pub fn extract_rgb(frame: &[u8], frame_w: u32, roi: Roi) -> Vec<u8> {
    let (fw, w, h) = (frame_w as usize, roi.w as usize, roi.h as usize);
    let mut out = vec![0u8; w * h * 3];
    for row in 0..h {
        let src = (roi.y as usize + row) * fw + roi.x as usize;
        let dst = row * w;
        for x in 0..w {
            let s = (src + x) * 3;
            let d = (dst + x) * 3;
            out[d] = frame[s];
            out[d + 1] = frame[s + 1];
            out[d + 2] = frame[s + 2];
        }
    }
    out
}

/// Copy the ROI's mask out of a full-frame mask.
pub fn extract_mask(mask: &[u8], frame_w: u32, roi: Roi) -> Vec<u8> {
    let (fw, w, h) = (frame_w as usize, roi.w as usize, roi.h as usize);
    let mut out = vec![0u8; w * h];
    for row in 0..h {
        let src = (roi.y as usize + row) * fw + roi.x as usize;
        let dst = row * w;
        out[dst..dst + w].copy_from_slice(&mask[src..src + w]);
    }
    out
}

/// Bilinear resample of RGB24. Used both to shrink a ROI for inference and to
/// bring the result back up.
pub fn resize_rgb24(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    if sw == dw && sh == dh {
        return src.to_vec();
    }
    let (sw, sh, dw, dh) = (sw as usize, sh as usize, dw as usize, dh as usize);
    let mut out = vec![0u8; dw * dh * 3];
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return out;
    }
    for y in 0..dh {
        // Map destination centre to source space.
        let fy = ((y as f64 + 0.5) * sh as f64 / dh as f64) - 0.5;
        let y0 = fy.floor().clamp(0.0, sh as f64 - 1.0) as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let wy = (fy - y0 as f64).clamp(0.0, 1.0);
        for x in 0..dw {
            let fx = ((x as f64 + 0.5) * sw as f64 / dw as f64) - 0.5;
            let x0 = fx.floor().clamp(0.0, sw as f64 - 1.0) as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let wx = (fx - x0 as f64).clamp(0.0, 1.0);
            for c in 0..3 {
                let p00 = src[(y0 * sw + x0) * 3 + c] as f64;
                let p10 = src[(y0 * sw + x1) * 3 + c] as f64;
                let p01 = src[(y1 * sw + x0) * 3 + c] as f64;
                let p11 = src[(y1 * sw + x1) * 3 + c] as f64;
                let top = p00 * (1.0 - wx) + p10 * wx;
                let bot = p01 * (1.0 - wx) + p11 * wx;
                out[(y * dw + x) * 3 + c] = (top * (1.0 - wy) + bot * wy).round() as u8;
            }
        }
    }
    out
}

/// Resample a single-channel mask.
///
/// Uses area coverage rather than plain bilinear: a downscaled mask must stay
/// *covering* the removed region. Bilinear would fade thin strokes below the
/// threshold and the model would be told to keep pixels it should remove.
pub fn resize_mask(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    if sw == dw && sh == dh {
        return src.to_vec();
    }
    let (sw, sh, dw, dh) = (sw as usize, sh as usize, dw as usize, dh as usize);
    let mut out = vec![0u8; dw * dh];
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return out;
    }
    for y in 0..dh {
        let sy0 = (y * sh) / dh;
        let sy1 = ((y + 1) * sh).div_ceil(dh).max(sy0 + 1).min(sh);
        for x in 0..dw {
            let sx0 = (x * sw) / dw;
            let sx1 = ((x + 1) * sw).div_ceil(dw).max(sx0 + 1).min(sw);
            let mut sum = 0u32;
            let mut count = 0u32;
            for yy in sy0..sy1 {
                for xx in sx0..sx1 {
                    sum += src[yy * sw + xx] as u32;
                    count += 1;
                }
            }
            // Any coverage at all means "remove here" — the cost of being
            // slightly too eager is a softer edge, whereas missing coverage
            // leaves the artifact visibly in place.
            out[y * dw + x] = if count > 0 && sum / count >= 32 {
                255
            } else if count > 0 && sum > 0 {
                (sum / count) as u8
            } else {
                0
            };
        }
    }
    out
}

/// Blend a reconstructed ROI back into the full frame.
///
/// `patch` is at ROI resolution (`roi.w` x `roi.h`); `mask` is a single channel
/// at the same resolution where 255 means "take the patch" and 0 means "keep
/// the original". Values in between produce the feathered seam, which is what
/// stops the result reading as a pasted rectangle.
pub fn composite(frame: &mut [u8], frame_w: u32, roi: Roi, patch: &[u8], mask: &[u8]) {
    let fw = frame_w as usize;
    let (w, h) = (roi.w as usize, roi.h as usize);
    if patch.len() < w * h * 3 || mask.len() < w * h {
        return;
    }
    for row in 0..h {
        let frow = (roi.y as usize + row) * fw + roi.x as usize;
        let prow = row * w;
        for x in 0..w {
            let a = mask[prow + x];
            if a == 0 {
                continue;
            }
            let fi = (frow + x) * 3;
            let pi = (prow + x) * 3;
            if a == 255 {
                frame[fi] = patch[pi];
                frame[fi + 1] = patch[pi + 1];
                frame[fi + 2] = patch[pi + 2];
            } else {
                let t = a as f64 / 255.0;
                for c in 0..3 {
                    let o = frame[fi + c] as f64;
                    let p = patch[pi + c] as f64;
                    frame[fi + c] = (o * (1.0 - t) + p * t).round() as u8;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect_mask(fw: u32, fh: u32, x0: u32, y0: u32, x1: u32, y1: u32) -> Vec<u8> {
        let mut m = vec![0u8; (fw * fh) as usize];
        for y in y0..=y1 {
            for x in x0..=x1 {
                m[(y * fw + x) as usize] = 255;
            }
        }
        m
    }

    #[test]
    fn mask_bounds_finds_the_tight_box() {
        let m = rect_mask(20, 20, 5, 7, 9, 11);
        assert_eq!(mask_bounds(&m, 20, 20), Some((5, 7, 9, 11)));
    }

    #[test]
    fn empty_mask_has_no_bounds() {
        assert_eq!(mask_bounds(&vec![0u8; 100], 10, 10), None);
    }

    /// The ROI must be *larger* than the mask — that padding is the model's
    /// context, and without it reconstruction quality collapses.
    #[test]
    fn roi_is_padded_beyond_the_mask() {
        let m = rect_mask(200, 200, 100, 100, 149, 129); // 50 x 30
        let p = plan(&m, 200, 200, 25, 512, 8).expect("plan");
        assert!(p.roi.w >= 100, "ROI width {} too small", p.roi.w);
        assert!(p.roi.h >= 80, "ROI height {} too small", p.roi.h);
        assert!(p.roi.w < 200, "ROI must stay inside the frame");
    }

    /// Padding is clamped at the frame edges instead of wrapping or panicking.
    #[test]
    fn roi_clamps_at_frame_edges() {
        let m = rect_mask(100, 100, 0, 0, 5, 5);
        let p = plan(&m, 100, 100, 40, 512, 8).expect("plan");
        assert_eq!(p.roi.x, 0);
        assert_eq!(p.roi.y, 0);
        assert!(p.roi.x + p.roi.w <= 100);
        assert!(p.roi.y + p.roi.h <= 100);
    }

    /// Inference size must never exceed the policy cap.
    #[test]
    fn infer_size_respects_max_edge() {
        let (w, h) = infer_size(1920, 1080, 256, 8);
        assert!(max(w, h) <= 256, "got {w}x{h}");
        assert_eq!(w % 8, 0, "width must stay aligned");
        assert_eq!(h % 8, 0, "height must stay aligned");
    }

    /// A small ROI is never upscaled past its own size by `infer_size`.
    #[test]
    fn infer_size_never_grows_the_roi() {
        let (w, h) = infer_size(64, 32, 512, 8);
        assert!(w <= 64 && h <= 32, "grew to {w}x{h}");
    }

    #[test]
    fn extract_and_composite_round_trip() {
        let fw = 16u32;
        let fh = 16u32;
        let mut frame = vec![10u8; (fw * fh * 3) as usize];
        let roi = Roi {
            x: 4,
            y: 4,
            w: 4,
            h: 4,
        };
        let patch = vec![200u8; 4 * 4 * 3];
        let mask = vec![255u8; 16];
        composite(&mut frame, fw, roi, &patch, &mask);
        // Inside the ROI the patch won; outside it nothing changed.
        let inside = ((roi.y + 1) * fw + roi.x + 1) as usize * 3;
        assert_eq!(&frame[inside..inside + 3], &[200, 200, 200]);
        let outside = (0 * fw + 0) as usize * 3;
        assert_eq!(&frame[outside..outside + 3], &[10, 10, 10]);
    }

    /// A zero mask must leave the frame byte-identical.
    #[test]
    fn zero_mask_is_a_no_op() {
        let fw = 8u32;
        let mut frame = vec![7u8; (fw * 8 * 3) as usize];
        let before = frame.clone();
        composite(
            &mut frame,
            fw,
            Roi {
                x: 2,
                y: 2,
                w: 4,
                h: 4,
            },
            &vec![255u8; 48],
            &vec![0u8; 16],
        );
        assert_eq!(frame, before);
    }

    /// Downscaling a thin mask must still mark those pixels for removal —
    /// averaging alone would erase a 1px stroke.
    #[test]
    fn downscaled_mask_keeps_thin_strokes() {
        let sw = 8u32;
        let sh = 8u32;
        let mut m = vec![0u8; 64];
        for x in 0..8 {
            m[(3 * sw + x) as usize] = 255; // one thin row
        }
        let small = resize_mask(&m, sw, sh, 4, 4);
        assert!(
            small.iter().any(|v| *v == 255),
            "thin stroke vanished: {small:?}"
        );
    }

    #[test]
    fn resize_identity_is_exact() {
        let src = vec![1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        assert_eq!(resize_rgb24(&src, 2, 2, 2, 2), src);
    }
}
