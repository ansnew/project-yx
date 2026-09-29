//! Built-in, non-neural inpainting. Always available.
//!
//! # Why this engine exists
//!
//! The brief makes LaMa the *primary* engine but requires the editor to keep
//! working without it. On a machine with no model installed, this engine still
//! produces a usable result instead of a dead button.
//!
//! # What it actually does
//!
//! Multi-scale **normalised-convolution** fill (the classic "push-pull"
//! inpainting). For every unknown pixel:
//!
//! ```text
//! value = Σ(neighbour_rgb × neighbour_weight) / Σ(neighbour_weight)
//! ```
//!
//! with `weight = 1` where the pixel is known and `0` inside the hole. It is
//! applied at geometrically increasing radii, and pixels that receive a value
//! become known for the next pass. That fills a hole of radius R in about
//! log2(R) passes rather than R, which is what keeps it viable on a low-end CPU.
//!
//! # Honest limits
//!
//! This reconstructs *smooth* content well — gradients, skies, walls, blurred
//! backgrounds. It cannot invent structure: text, faces, fences or fine detail
//! behind the mask will come out as a blur. That is precisely the case where
//! LaMa is better, and the reason LaMa is the primary engine.

use crate::engine::{
    EngineAvailability, InpaintError, InpaintingEngine, InputConstraints, RoiRequest, RoiResult,
};
use crate::EngineId;

/// Longest edge this engine will process. It is cheap, so it can afford to work
/// closer to native ROI resolution than a neural model.
const MAX_EDGE: u32 = 768;

#[derive(Debug, Default)]
pub struct BuiltInCpuEngine;

impl BuiltInCpuEngine {
    pub fn new() -> Self {
        Self
    }
}

impl InpaintingEngine for BuiltInCpuEngine {
    fn id(&self) -> EngineId {
        EngineId::BuiltInCpu
    }

    fn display_name(&self) -> &'static str {
        "Built-in CPU remover"
    }

    /// Nothing to load and nothing to detect, so this is always ready. The
    /// whole point of this engine is that it never blocks the user.
    fn availability(&self) -> EngineAvailability {
        EngineAvailability::Ready
    }

    fn input_constraints(&self) -> InputConstraints {
        InputConstraints {
            max_edge: MAX_EDGE,
            align: 1,
            native_size: 256,
        }
    }

    fn inpaint_roi(&self, req: RoiRequest<'_>) -> Result<RoiResult, InpaintError> {
        let (w, h) = (req.width as usize, req.height as usize);
        if w == 0 || h == 0 {
            return Err(InpaintError::InvalidInput("empty ROI".into()));
        }
        let need = w * h * 3;
        if req.rgb.len() < need {
            return Err(InpaintError::InvalidInput(format!(
                "rgb buffer {} bytes, need {need}",
                req.rgb.len()
            )));
        }
        if req.mask.len() < w * h {
            return Err(InpaintError::InvalidInput(format!(
                "mask buffer {} entries, need {}",
                req.mask.len(),
                w * h
            )));
        }

        let mut out = req.rgb[..need].to_vec();
        fill_holes(&mut out, &req.mask[..w * h], w, h);

        Ok(RoiResult {
            rgb: out,
            width: req.width,
            height: req.height,
        })
    }
}

/// Fill every masked pixel of an in-place RGB24 buffer.
pub(crate) fn fill_holes(rgb: &mut [u8], mask: &[u8], w: usize, h: usize) {
    let n = w * h;
    if n == 0 {
        return;
    }
    // Known = "keep". A pixel is a hole when the mask says remove.
    let mut known: Vec<u8> = mask
        .iter()
        .take(n)
        .map(|m| if *m == 0 { 1u8 } else { 0u8 })
        .collect();

    let holes: usize = known.iter().map(|k| 1 - *k as usize).sum();
    if holes == 0 {
        return; // nothing to do
    }
    if holes == n {
        // Every pixel is masked: there is nothing to reconstruct from. Leave
        // the buffer as-is rather than dividing by zero and producing NaN-ish
        // garbage. The caller composites with the mask, so the region simply
        // stays as it was.
        return;
    }

    // Scratch buffers, allocated once and reused across every pass.
    let mut num = vec![0f32; n * 3];
    let mut den = vec![0f32; n];
    let mut tmp_num = vec![0f32; n * 3];
    let mut tmp_den = vec![0f32; n];

    // Radii grow geometrically; each pass propagates roughly `radius` pixels.
    // The bound keeps a pathological ROI from looping forever.
    let longest = w.max(h);
    let mut radius = 1usize;
    while radius <= longest * 2 {
        build_sources(rgb, &known, &mut num, &mut den, n);
        box_blur3_separable(&num, &mut tmp_num, w, h, radius);
        box_blur1_separable(&den, &mut tmp_den, w, h, radius);

        let mut changed = false;
        for p in 0..n {
            if known[p] != 0 {
                continue;
            }
            let d = tmp_den[p];
            if d <= 0.0 {
                continue; // still no known neighbour within this radius
            }
            let o = p * 3;
            for c in 0..3 {
                rgb[o + c] = (tmp_num[o + c] / d).round().clamp(0.0, 255.0) as u8;
            }
            known[p] = 1;
            changed = true;
        }

        if known.iter().all(|k| *k != 0) {
            break; // fully filled
        }
        if !changed && radius >= longest {
            break; // no progress possible at this scale
        }
        radius *= 2;
    }
}

/// num = rgb * known, den = known (as floats), for one pass.
fn build_sources(rgb: &[u8], known: &[u8], num: &mut [f32], den: &mut [f32], n: usize) {
    for p in 0..n {
        let k = known[p] as f32;
        den[p] = k;
        let o = p * 3;
        num[o] = rgb[o] as f32 * k;
        num[o + 1] = rgb[o + 1] as f32 * k;
        num[o + 2] = rgb[o + 2] as f32 * k;
    }
}

/// Separable box blur of a 3-channel f32 buffer into `out`.
fn box_blur3_separable(src: &[f32], out: &mut [f32], w: usize, h: usize, r: usize) {
    let mut tmp = vec![0f32; src.len()];
    // Horizontal
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let x0 = x.saturating_sub(r);
            let x1 = (x + r).min(w - 1);
            let inv = 1.0 / (x1 - x0 + 1) as f32;
            let mut a = 0f32;
            let mut b = 0f32;
            let mut c = 0f32;
            for k in x0..=x1 {
                let o = (row + k) * 3;
                a += src[o];
                b += src[o + 1];
                c += src[o + 2];
            }
            let o = (row + x) * 3;
            tmp[o] = a * inv;
            tmp[o + 1] = b * inv;
            tmp[o + 2] = c * inv;
        }
    }
    // Vertical
    for x in 0..w {
        for y in 0..h {
            let y0 = y.saturating_sub(r);
            let y1 = (y + r).min(h - 1);
            let inv = 1.0 / (y1 - y0 + 1) as f32;
            let mut a = 0f32;
            let mut b = 0f32;
            let mut c = 0f32;
            for k in y0..=y1 {
                let o = (k * w + x) * 3;
                a += tmp[o];
                b += tmp[o + 1];
                c += tmp[o + 2];
            }
            let o = (y * w + x) * 3;
            out[o] = a * inv;
            out[o + 1] = b * inv;
            out[o + 2] = c * inv;
        }
    }
}

/// Separable box blur of a single-channel f32 buffer into `out`.
fn box_blur1_separable(src: &[f32], out: &mut [f32], w: usize, h: usize, r: usize) {
    let mut tmp = vec![0f32; src.len()];
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let x0 = x.saturating_sub(r);
            let x1 = (x + r).min(w - 1);
            let inv = 1.0 / (x1 - x0 + 1) as f32;
            let mut a = 0f32;
            for k in x0..=x1 {
                a += src[row + k];
            }
            tmp[row + x] = a * inv;
        }
    }
    for x in 0..w {
        for y in 0..h {
            let y0 = y.saturating_sub(r);
            let y1 = (y + r).min(h - 1);
            let inv = 1.0 / (y1 - y0 + 1) as f32;
            let mut a = 0f32;
            for k in y0..=y1 {
                a += tmp[k * w + x];
            }
            out[y * w + x] = a * inv;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hole surrounded by a flat colour must take that colour — this is the
    /// basic correctness property of any inpainter.
    #[test]
    fn fills_a_hole_with_the_surrounding_colour() {
        let (w, h) = (16usize, 16usize);
        let mut rgb = vec![100u8; w * h * 3];
        let mut mask = vec![0u8; w * h];
        for y in 6..10 {
            for x in 6..10 {
                mask[y * w + x] = 255;
            }
        }
        fill_holes(&mut rgb, &mask, w, h);
        let p = (7 * w + 7) * 3;
        assert_eq!(&rgb[p..p + 3], &[100, 100, 100]);
    }

    /// Known pixels must be left byte-identical — an inpainter that touches
    /// unmasked detail would degrade the whole frame.
    #[test]
    fn known_pixels_are_never_modified() {
        let (w, h) = (12usize, 12usize);
        let mut rgb = vec![0u8; w * h * 3];
        for p in 0..w * h {
            rgb[p * 3] = (p % 251) as u8;
            rgb[p * 3 + 1] = 33;
            rgb[p * 3 + 2] = 77;
        }
        let before = rgb.clone();
        let mut mask = vec![0u8; w * h];
        mask[5 * w + 5] = 255;
        mask[5 * w + 6] = 255;
        fill_holes(&mut rgb, &mask, w, h);
        for p in 0..w * h {
            if mask[p] == 0 {
                let o = p * 3;
                assert_eq!(&rgb[o..o + 3], &before[o..o + 3], "pixel {p} changed");
            }
        }
    }

    /// A gradient must be continued through the hole rather than filled with a
    /// flat average — this is what separates a usable fill from a smear.
    #[test]
    fn continues_a_gradient() {
        let (w, h) = (32usize, 8usize);
        let mut rgb = vec![0u8; w * h * 3];
        for y in 0..h {
            for x in 0..w {
                let o = (y * w + x) * 3;
                let v = (x as f64 / (w - 1) as f64 * 200.0) as u8;
                rgb[o] = v;
                rgb[o + 1] = v;
                rgb[o + 2] = v;
            }
        }
        let mut mask = vec![0u8; w * h];
        for y in 0..h {
            for x in 12..20 {
                mask[y * w + x] = 255;
            }
        }
        fill_holes(&mut rgb, &mask, w, h);
        // Left side of the hole should be darker than the right side.
        let l = rgb[(4 * w + 13) * 3] as i32;
        let r = rgb[(4 * w + 19) * 3] as i32;
        assert!(r > l, "gradient not continued: left {l}, right {r}");
    }

    /// Fully-masked input has nothing to reconstruct from; it must not panic or
    /// produce garbage.
    #[test]
    fn fully_masked_is_safe() {
        let mut rgb = vec![9u8; 8 * 8 * 3];
        let mask = vec![255u8; 64];
        let before = rgb.clone();
        fill_holes(&mut rgb, &mask, 8, 8);
        assert_eq!(rgb, before, "must leave the buffer untouched");
    }

    /// Empty mask is a no-op.
    #[test]
    fn empty_mask_is_a_no_op() {
        let mut rgb = vec![5u8; 8 * 8 * 3];
        let mask = vec![0u8; 64];
        let before = rgb.clone();
        fill_holes(&mut rgb, &mask, 8, 8);
        assert_eq!(rgb, before);
    }

    #[test]
    fn engine_reports_ready_without_any_model() {
        let e = BuiltInCpuEngine::new();
        assert!(e.availability().is_ready());
        assert_eq!(e.id(), EngineId::BuiltInCpu);
    }

    /// Buffer-size mismatches must be rejected, not read out of bounds.
    #[test]
    fn rejects_mismatched_buffers() {
        let e = BuiltInCpuEngine::new();
        let rgb = vec![0u8; 3];
        let mask = vec![255u8; 100];
        let err = e
            .inpaint_roi(RoiRequest {
                rgb: &rgb,
                mask: &mask,
                width: 10,
                height: 10,
            })
            .unwrap_err();
        assert!(matches!(err, InpaintError::InvalidInput(_)));
    }
}
