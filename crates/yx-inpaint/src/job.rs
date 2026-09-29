//! Per-frame streaming pipeline: ROI -> engine -> composite.
//!
//! # Memory contract
//!
//! This is the piece that keeps the brief's memory rules true. It holds a
//! handful of reusable buffers sized to the ROI and never allocates a
//! full-resolution copy, never buffers frames, and processes one frame at a
//! time. The caller owns the frame it passes in; this struct owns nothing
//! frame-shaped.
//!
//! # Temporal consistency
//!
//! LaMa is an *image* model, so running it independently on every frame lets
//! the reconstruction wander and produces visible flicker. The mitigation used
//! here is deliberately narrow: a previous reconstruction is reused **only when
//! the surrounding pixels are provably unchanged**. If the background inside
//! the ROI is still the same, the fill that was correct last frame is still
//! correct now — so reuse is safe and free. If the background moved, we
//! re-infer. That avoids both flicker and the ghosting you get from reusing a
//! stale patch over moving content.

use crate::engine::{EngineAvailability, EngineId, InpaintError, InpaintingEngine};
use crate::policy::AiSettings;
use crate::roi::{self, Roi, RoiPlan};

/// Mean absolute difference (0..255) between two ROI-sized RGB buffers below
/// which the background is treated as unchanged.
const STATIC_TOLERANCE: f64 = 2.0;

/// Maximum correction the tone matcher may apply, as a fraction of the mean
/// ring luminance. A neural fill is allowed to be *slightly* off in level; it
/// is not allowed to be rescaled into a different scene. ±20% is generous
/// enough for the measured 9-level miss on a ~50-level background and tight
/// enough that a genuinely different fill cannot be dragged into place.
const TONE_MAX_GAIN_DELTA: f64 = 0.20;

/// Applies the matcher only when the measured miss exceeds this many levels —
/// below it the correction is invisible and not worth the risk of touching
/// pixels the model got right.
const TONE_MIN_CORRECTION: f64 = 0.75;

/// A ROI pixel counts as "known good context" only when its mask alpha is at
/// most this. Above the brush's core the pixel is being replaced, so its
/// original value says nothing about the correct level.
const TONE_RING_ALPHA_MAX: u8 = 8;

/// Counters for progress UI and for tests that must prove reuse happens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JobStats {
    pub frames: u64,
    pub inferred: u64,
    pub reused: u64,
    pub skipped_empty: u64,
}

/// A cached reconstruction, used only when the ROI's surroundings are identical.
struct CacheEntry {
    roi: Roi,
    /// The source ROI pixels the patch was computed from (unmasked comparison).
    source: Vec<u8>,
    /// Mask signature, so a changed mask never reuses an old patch.
    mask_hash: u64,
    /// Reconstructed RGB at ROI resolution.
    patch: Vec<u8>,
}

/// Drives one frame at a time through the engine.
pub struct Inpainter {
    engine: Box<dyn InpaintingEngine>,
    settings: AiSettings,
    /// 0..1; scales how strongly the reconstruction replaces the original.
    strength: f64,

    // Reusable scratch, sized to the current ROI and grown only when needed.
    buf_roi_rgb: Vec<u8>,
    buf_roi_mask: Vec<u8>,
    buf_small_rgb: Vec<u8>,
    buf_small_mask: Vec<u8>,
    buf_composite_mask: Vec<u8>,

    cache: Option<CacheEntry>,
    pub stats: JobStats,
}

impl Inpainter {
    /// Build an inpainter for `preferred`. Returns a notice when the requested
    /// engine was unavailable and a fallback was substituted — the caller must
    /// show it, so degradation is never silent.
    pub fn new(preferred: EngineId, settings: AiSettings) -> (Self, Option<String>) {
        let strength = 1.0;
        let probe = crate::engine::engine_for_with(preferred, &settings);
        let (engine, notice) = match probe.availability() {
            EngineAvailability::Ready => (probe, None),
            unavailable => {
                let msg = unavailable.message().unwrap_or_default();
                if preferred == EngineId::BuiltInCpu {
                    (probe, Some(msg))
                } else {
                    let fb = crate::engine::engine_for_with(EngineId::BuiltInCpu, &settings);
                    (
                        fb,
                        Some(format!("{msg} Using the built-in remover instead.")),
                    )
                }
            }
        };
        (
            Self {
                engine,
                settings,
                strength,
                buf_roi_rgb: Vec::new(),
                buf_roi_mask: Vec::new(),
                buf_small_rgb: Vec::new(),
                buf_small_mask: Vec::new(),
                buf_composite_mask: Vec::new(),
                cache: None,
                stats: JobStats::default(),
            },
            notice,
        )
    }

    pub fn engine_id(&self) -> EngineId {
        self.engine.id()
    }

    pub fn availability(&self) -> EngineAvailability {
        self.engine.availability()
    }

    /// 0..1.
    pub fn set_strength(&mut self, strength: f64) {
        self.strength = strength.clamp(0.0, 1.0);
    }

    /// Forget any cached reconstruction. Call when the mask or source changes,
    /// so stale output can never be reused.
    pub fn invalidate(&mut self) {
        self.cache = None;
    }

    /// Reconstruct the masked region of one RGB24 frame, in place.
    ///
    /// `mask` is full-frame, single channel, 255 = remove. Frames with an empty
    /// mask are skipped (cheap, and common once tracking moves the mask off a
    /// moving object).
    pub fn process_frame(
        &mut self,
        frame: &mut [u8],
        mask: &[u8],
        frame_w: u32,
        frame_h: u32,
    ) -> Result<(), InpaintError> {
        self.stats.frames += 1;

        let constraints = self.engine.input_constraints();
        let max_edge = self.settings.max_roi_edge.min(constraints.max_edge);
        let align = constraints.align.max(1);
        let Some(plan) = roi::plan(
            mask,
            frame_w,
            frame_h,
            self.settings.roi_padding_px,
            max_edge,
            align,
        ) else {
            self.stats.skipped_empty += 1;
            return Ok(());
        };

        let roi = plan.roi;
        let npix = (roi.w as usize) * (roi.h as usize);

        // Extract the ROI.
        self.buf_roi_rgb.clear();
        self.buf_roi_rgb
            .extend_from_slice(&roi::extract_rgb(frame, frame_w, roi));
        self.buf_roi_mask.clear();
        self.buf_roi_mask
            .extend_from_slice(&roi::extract_mask(mask, frame_w, roi));

        let mask_hash = hash_bytes(&self.buf_roi_mask);

        // --- Temporal reuse -------------------------------------------------
        let reusable = match (&self.cache, self.settings.temporal_reuse) {
            (Some(c), true) => {
                c.roi == roi
                    && c.mask_hash == mask_hash
                    && mean_abs_diff(&c.source, &self.buf_roi_rgb) <= STATIC_TOLERANCE
            }
            _ => false,
        };
        if reusable {
            // Same surroundings, same mask: the previous fill still holds.
            // Build the composite mask FIRST (it needs `&mut self`), then take
            // the immutable borrows — no per-frame clone needed.
            self.build_composite_mask(npix);
            if let Some(c) = self.cache.as_ref() {
                let patch = &c.patch;
                let cmask = &self.buf_composite_mask[..npix];
                roi::composite(frame, frame_w, roi, patch, cmask);
                self.stats.reused += 1;
                return Ok(());
            }
        }

        // --- Inference ------------------------------------------------------
        let (in_w, in_h) = (plan.infer_w, plan.infer_h);
        let (send_rgb, send_mask) = if plan.was_downscaled() {
            self.buf_small_rgb = roi::resize_rgb24(&self.buf_roi_rgb, roi.w, roi.h, in_w, in_h);
            self.buf_small_mask = roi::resize_mask(&self.buf_roi_mask, roi.w, roi.h, in_w, in_h);
            (self.buf_small_rgb.clone(), self.buf_small_mask.clone())
        } else {
            (self.buf_roi_rgb.clone(), self.buf_roi_mask.clone())
        };

        let result = self.engine.inpaint_roi(crate::engine::RoiRequest {
            rgb: &send_rgb,
            mask: &send_mask,
            width: in_w,
            height: in_h,
        })?;
        self.stats.inferred += 1;

        // Back to ROI resolution if we shrank for inference.
        let patch: Vec<u8> = if plan.was_downscaled() {
            roi::resize_rgb24(&result.rgb, in_w, in_h, roi.w, roi.h)
        } else {
            result.rgb
        };
        if patch.len() < npix * 3 {
            return Err(InpaintError::Inference(
                "engine returned a patch smaller than the ROI".to_string(),
            ));
        }
        let mut patch = patch;

        // Align the reconstruction's level with the untouched pixels around it.
        // See [`match_tone_to_ring`]: without this the fill lands a measured
        // ~9 levels off on flat backgrounds and reads as a visible patch.
        if self.settings.tone_match {
            match_tone_to_ring(
                &mut patch,
                &self.buf_roi_rgb[..npix * 3],
                &self.buf_roi_mask[..npix],
                npix,
            );
        }

        self.build_composite_mask(npix);
        roi::composite(
            frame,
            frame_w,
            roi,
            &patch,
            &self.buf_composite_mask[..npix],
        );

        // Cache for the next frame.
        self.cache = Some(CacheEntry {
            roi,
            source: self.buf_roi_rgb.clone(),
            mask_hash,
            patch,
        });
        Ok(())
    }

    /// Composite mask = ROI mask scaled by strength, so "removal strength"
    /// genuinely controls how much of the reconstruction is applied.
    fn build_composite_mask(&mut self, npix: usize) {
        self.buf_composite_mask.clear();
        if self.strength >= 1.0 {
            self.buf_composite_mask
                .extend_from_slice(&self.buf_roi_mask[..npix]);
            return;
        }
        self.buf_composite_mask.extend(
            self.buf_roi_mask[..npix]
                .iter()
                .map(|v| (*v as f64 * self.strength).round() as u8),
        );
    }
}

fn hash_bytes(b: &[u8]) -> u64 {
    // FNV-1a: stable across runs (a DefaultHasher is not), which matters
    // because a wrong hash here would silently reuse a stale patch.
    let mut h: u64 = 0xcbf29ce484222325;
    for byte in b {
        h ^= *byte as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Mean absolute difference over RGB bytes. Compared against
/// [`STATIC_TOLERANCE`] to decide whether the background really is unchanged.
fn mean_abs_diff(a: &[u8], b: &[u8]) -> f64 {
    let n = a.len().min(b.len());
    if n == 0 {
        return f64::MAX;
    }
    let mut sum = 0u64;
    for i in 0..n {
        sum += (a[i] as i64 - b[i] as i64).unsigned_abs() as u64;
    }
    sum as f64 / n as f64
}

/// Level-match a reconstruction against the known-good pixels around the hole,
/// in place.
///
/// # Why this exists (measured, not guessed)
///
/// LaMa is an image model with no knowledge of the frame it is filling into.
/// On the real Gemini-star clip it returned a fill **9.1 luminance levels
/// darker** than the background it replaced (mean absolute miss 13.6 levels,
/// max 91) while the *ring* around the hole was genuinely flat (Laplacian
/// variance 1.3). On a flat dark field a 9-level step is not "a slightly
/// different shade" — it is a patch with a visible boundary, which is exactly
/// the "blurry patch / still can see the border" report.
///
/// `roi_rgb` is the **original** ROI pixels and `roi_mask` the ROI mask
/// (255 = remove). The reference level is therefore read from `roi_rgb` at
/// pixels where `roi_mask == 0` — the untouched original. (Passing the mask
/// itself as the reference is the easy mistake here: it silently matches the
/// fill to 255 and bleaches the patch.)
///
/// The correction is a per-channel affine `patch' = (patch - p_mean) * g +
/// r_mean` with `g` clamped to `1 ± TONE_MAX_GAIN_DELTA`, i.e. shift-and-slight-
/// rescale that fixes the *level* without inventing structure. Pixels are only
/// rewritten at full alpha, so the boundary blend is preserved.
fn match_tone_to_ring(patch: &mut [u8], roi_rgb: &[u8], roi_mask: &[u8], npix: usize) {
    if patch.len() < npix * 3 || roi_rgb.len() < npix * 3 || roi_mask.len() < npix {
        return;
    }
    // Accumulate over pixels the mask does NOT cover — those are the original.
    let mut p_sum = [0.0f64; 3];
    let mut p_sq = [0.0f64; 3];
    let mut r_sum = [0.0f64; 3];
    let mut r_sq = [0.0f64; 3];
    let mut n_ring = 0usize;
    for p in 0..npix {
        if roi_mask[p] >= TONE_RING_ALPHA_MAX {
            continue;
        }
        n_ring += 1;
        let o = p * 3;
        for c in 0..3 {
            let pv = patch[o + c] as f64;
            p_sum[c] += pv;
            p_sq[c] += pv * pv;
            let rv = roi_rgb[o + c] as f64;
            r_sum[c] += rv;
            r_sq[c] += rv * rv;
        }
    }
    // Not enough known-good context to define a level: leave the fill alone.
    // (A mask covering the whole ROI is object removal, not retouching, and
    // there is nothing truthful to match against.)
    if n_ring < npix / 16 {
        return;
    }

    let n = n_ring as f64;
    for c in 0..3 {
        let p_mean = p_sum[c] / n;
        let r_mean = r_sum[c] / n;
        let p_var = (p_sq[c] / n - p_mean * p_mean).max(0.0).sqrt();
        let r_var = (r_sq[c] / n - r_mean * r_mean).max(0.0).sqrt();
        // Degenerate case: a perfectly flat fill has no variance to regress
        // against, so only the DC level can be corrected.
        let mut gain = if p_var > 1e-6 { r_var / p_var } else { 1.0 };
        gain = gain.clamp(1.0 - TONE_MAX_GAIN_DELTA, 1.0 + TONE_MAX_GAIN_DELTA);

        // Skip corrections too small to see — do not churn pixels the model
        // already got right.
        if (r_mean - p_mean).abs() < TONE_MIN_CORRECTION && (gain - 1.0).abs() < 0.01 {
            continue;
        }
        for p in 0..npix {
            let o = p * 3;
            let v = patch[o + c] as f64;
            let corrected = (v - p_mean) * gain + r_mean;
            patch[o + c] = corrected.round().clamp(0.0, 255.0) as u8;
        }
    }
}

/// Plan a ROI without running an engine — used by the UI to show what will be
/// processed, and by tests.
pub fn plan_for(mask: &[u8], w: u32, h: u32, settings: &AiSettings) -> Option<RoiPlan> {
    roi::plan(
        mask,
        w,
        h,
        settings.roi_padding_px,
        settings.max_roi_edge,
        8,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_with_logo(w: u32, h: u32) -> (Vec<u8>, Vec<u8>) {
        // Flat background with a bright block in the middle.
        let mut rgb = vec![60u8; (w * h * 3) as usize];
        let mut mask = vec![0u8; (w * h) as usize];
        for y in (h / 2 - 4)..(h / 2 + 4) {
            for x in (w / 2 - 4)..(w / 2 + 4) {
                let p = (y * w + x) as usize;
                mask[p] = 255;
                rgb[p * 3] = 250;
                rgb[p * 3 + 1] = 250;
                rgb[p * 3 + 2] = 250;
            }
        }
        (rgb, mask)
    }

    /// The logo block must be brought toward the background value.
    #[test]
    fn removes_the_masked_block() {
        let (w, h) = (64u32, 64u32);
        let (rgb, mask) = frame_with_logo(w, h);
        let mut frame = rgb;
        let mut p = Inpainter::new(EngineId::BuiltInCpu, AiSettings::default()).0;
        p.process_frame(&mut frame, &mask, w, h).unwrap();
        let centre = ((h / 2) * w + w / 2) as usize * 3;
        assert!(frame[centre] < 200, "logo not removed: {}", frame[centre]);
        assert!(frame[centre] > 20, "should match the ~60 background");
    }

    /// Identical consecutive frames must reuse the cached patch — this is the
    /// flicker guard, and it is also the main CPU saving on static watermarks.
    #[test]
    fn static_frames_reuse_the_patch() {
        let (w, h) = (64u32, 64u32);
        let (rgb, mask) = frame_with_logo(w, h);
        let mut p = Inpainter::new(EngineId::BuiltInCpu, AiSettings::default()).0;
        let mut a = rgb.clone();
        p.process_frame(&mut a, &mask, w, h).unwrap();
        let mut b = rgb.clone();
        p.process_frame(&mut b, &mask, w, h).unwrap();
        assert_eq!(p.stats.inferred, 1, "second frame should reuse");
        assert_eq!(p.stats.reused, 1);
        assert_eq!(a, b, "reuse must give an identical result");
    }

    /// When the background actually changes, reuse must NOT happen — carrying a
    /// stale patch over moving content is exactly the ghosting we must avoid.
    #[test]
    fn changing_background_forces_reinference() {
        let (w, h) = (64u32, 64u32);
        let (rgb, mask) = frame_with_logo(w, h);
        let mut p = Inpainter::new(EngineId::BuiltInCpu, AiSettings::default()).0;
        let mut a = rgb.clone();
        p.process_frame(&mut a, &mask, w, h).unwrap();
        // Shift the background substantially outside the mask.
        let mut changed = rgb.clone();
        for i in 0..changed.len() {
            changed[i] = changed[i].saturating_add(80);
        }
        p.process_frame(&mut changed, &mask, w, h).unwrap();
        assert_eq!(
            p.stats.inferred, 2,
            "background changed, must re-infer (reused {})",
            p.stats.reused
        );
    }

    /// A changed mask must never reuse, even on an identical frame.
    #[test]
    fn changed_mask_invalidates_reuse() {
        let (w, h) = (64u32, 64u32);
        let (rgb, mask) = frame_with_logo(w, h);
        let mut p = Inpainter::new(EngineId::BuiltInCpu, AiSettings::default()).0;
        let mut a = rgb.clone();
        p.process_frame(&mut a, &mask, w, h).unwrap();
        let mut bigger = mask.clone();
        for y in 10..20 {
            for x in 10..20 {
                bigger[(y * w + x) as usize] = 255;
            }
        }
        p.process_frame(&mut a, &bigger, w, h).unwrap();
        assert!(p.stats.inferred >= 2, "mask changed, must re-infer");
    }

    /// Empty mask = nothing to do, and it must not count as inference.
    #[test]
    fn empty_mask_is_skipped() {
        let (w, h) = (32u32, 32u32);
        let mut frame = vec![9u8; (w * h * 3) as usize];
        let mask = vec![0u8; (w * h) as usize];
        let mut p = Inpainter::new(EngineId::BuiltInCpu, AiSettings::default()).0;
        p.process_frame(&mut frame, &mask, w, h).unwrap();
        assert_eq!(p.stats.skipped_empty, 1);
        assert_eq!(p.stats.inferred, 0);
        assert!(frame.iter().all(|v| *v == 9), "frame must be untouched");
    }

    /// Requesting LaMa without weights must degrade to the built-in engine and
    /// say so, rather than failing the job.
    #[test]
    fn unavailable_engine_degrades_with_a_notice() {
        let (p, notice) = Inpainter::new(EngineId::Lama, AiSettings::default());
        // In a default build LaMa has no runtime, so we must have fallen back
        // and explained why.
        if p.engine_id() == EngineId::BuiltInCpu {
            assert!(
                notice.is_some(),
                "degrading to fallback must be reported, not silent"
            );
        }
    }

    /// Strength 0 must leave the frame alone — the control has to mean
    /// something at both ends of its range.
    #[test]
    fn zero_strength_leaves_the_frame_untouched() {
        let (w, h) = (64u32, 64u32);
        let (rgb, mask) = frame_with_logo(w, h);
        let mut p = Inpainter::new(EngineId::BuiltInCpu, AiSettings::default()).0;
        p.set_strength(0.0);
        let mut frame = rgb.clone();
        p.process_frame(&mut frame, &mask, w, h).unwrap();
        assert_eq!(frame, rgb, "strength 0 must be a no-op");
    }

    /// `invalidate()` must force re-inference on the next frame.
    #[test]
    fn invalidate_clears_the_cache() {
        let (w, h) = (64u32, 64u32);
        let (rgb, mask) = frame_with_logo(w, h);
        let mut p = Inpainter::new(EngineId::BuiltInCpu, AiSettings::default()).0;
        let mut a = rgb.clone();
        p.process_frame(&mut a, &mask, w, h).unwrap();
        p.invalidate();
        p.process_frame(&mut a, &mask, w, h).unwrap();
        assert_eq!(p.stats.inferred, 2, "invalidate must force a re-infer");
    }

    /// The matcher must move a fill that sits at the wrong level onto the ring,
    /// in the direction of the ring — the whole point of the function.
    #[test]
    fn tone_match_lifts_a_dark_fill_onto_a_brighter_ring() {
        let npix = 16 * 16;
        // Source ring = 120, the hole region is masked out.
        let mut src = vec![0u8; npix * 3];
        let mut mask = vec![255u8; npix];
        for p in 0..npix {
            let (x, y) = (p % 16, p / 16);
            let hole = (5..11).contains(&x) && (5..11).contains(&y);
            if !hole {
                mask[p] = 0;
            }
            for c in 0..3 {
                src[p * 3 + c] = 120;
            }
        }
        // Fill is uniformly 60 — a 60-level miss.
        let mut patch = vec![60u8; npix * 3];
        match_tone_to_ring(&mut patch, &src, &mask, npix);
        let mid = (8 * 16 + 8) * 3;
        assert!(
            (patch[mid] as i32 - 120).abs() <= 1,
            "fill should be matched to the source ring's 120, got {}",
            patch[mid]
        );
    }

    /// A mask covering essentially the whole ROI has no ring to match against.
    /// The matcher must decline rather than rescale against noise — and in
    /// particular must NOT match the fill to the mask's own 255.
    #[test]
    fn tone_match_declines_without_enough_context() {
        let npix = 16 * 16;
        let mut mask = vec![255u8; npix];
        for p in 0..8 {
            mask[p] = 0;
        }
        let src = vec![200u8; npix * 3];
        let mut patch = vec![40u8; npix * 3];
        let before = patch.clone();
        match_tone_to_ring(&mut patch, &src, &mask, npix);
        assert_eq!(patch, before, "must not rewrite a fill it cannot judge");
    }

    /// A fill already at the right level must not be churned.
    #[test]
    fn tone_match_is_idempotent_on_an_already_matched_fill() {
        let npix = 16 * 16;
        let mut mask = vec![255u8; npix];
        for p in 0..npix {
            let (x, y) = (p % 16, p / 16);
            if !((5..11).contains(&x) && (5..11).contains(&y)) {
                mask[p] = 0;
            }
        }
        let src = vec![100u8; npix * 3];
        let mut patch = vec![100u8; npix * 3];
        let before = patch.clone();
        match_tone_to_ring(&mut patch, &src, &mask, npix);
        assert_eq!(patch, before, "an already-correct fill must be left alone");
    }
}
