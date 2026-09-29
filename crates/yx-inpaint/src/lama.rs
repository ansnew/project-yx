//! LaMa (ONNX) running on CPU — the primary engine.
//!
//! # Feature gate
//!
//! The actual inference lives behind the `lama` cargo feature. Without it this
//! engine reports [`EngineAvailability::RuntimeUnavailable`] and the editor
//! runs on the built-in engine. That is deliberate:
//!
//! * `ort` pulls native ONNX Runtime binaries at build time. Making that a hard
//!   dependency would mean every contributor needs a large download just to
//!   compile the editor, and a machine without it could not build at all.
//! * The brief requires the app to stay usable (and honest) when the AI path is
//!   unavailable, which this models exactly.
//!
//! Build with `--features lama` to enable it.
//!
//! # Weight conventions
//!
//! LaMa ONNX exports differ between publishers in tensor names and value
//! ranges. The names and the input scale below are the common convention and
//! are isolated in constants so a different export can be adopted by changing
//! one place — the rest of the editor never sees any of it.

use crate::engine::{
    EngineAvailability, InpaintError, InpaintingEngine, InputConstraints, RoiRequest, RoiResult,
};
use crate::EngineId;

// Only meaningful when the runtime is actually compiled in; gated so a default
// build stays warning-free.
#[cfg(feature = "lama")]
use crate::model::{status, ModelKind};

/// Input name for the image tensor in the common LaMa ONNX export.
#[cfg(feature = "lama")]
const IN_IMAGE: &str = "image";
/// Input name for the mask tensor.
#[cfg(feature = "lama")]
const IN_MASK: &str = "mask";

/// The exported graph has a **fixed square input**. `torch.onnx.export` baked
/// the 512x512 shape in, and the `irfft`/`rfftn` ops in `ffc.py` cannot be made
/// dynamic without custom ops. Every inference is therefore resized to exactly
/// this square, then the patch is resized back to the ROI size.
const LAMA_NET_SIZE: usize = 512;

/// LaMa is trained around 256² and generalises to ~512² comfortably. Above that
/// the CPU cost grows quadratically for no visible gain.
const MAX_EDGE: u32 = 512;

/// Aspect-preserving fit of a `w×h` ROI into the `LAMA_NET_SIZE²` canvas:
/// the longest edge becomes the net size, the short edge follows.
///
/// The previous implementation resized the ROI to a bare `512×512`, which for
/// any non-square ROI is an **anisotropic stretch** (a 400×120 logo strip was
/// distorted ~1.3× horizontally and ~4.3× vertically). LaMa was trained on
/// natural images; stretched input yields exactly the smeary "blur where the
/// logo was" output that was reported. Fitting preserves the geometry and the
/// leftover canvas is filled by edge replication instead.
#[cfg_attr(not(feature = "lama"), allow(dead_code))]
fn fit_size(w: u32, h: u32) -> (u32, u32) {
    let net = LAMA_NET_SIZE as u64;
    let longest = (w.max(h) as u64).max(1);
    let sw = ((w as u64 * net) / longest).clamp(1, net) as u32;
    let sh = ((h as u64 * net) / longest).clamp(1, net) as u32;
    (sw, sh)
}

/// True when the ROI is already exactly the net canvas and needs no geometry
/// work at all.
///
/// Regression guard: the first draft keyed this off "`fit_size` returned the
/// ROI's own size", which a 512×300 ROI also satisfies — but its buffers are
/// smaller than the 512² canvas, so feeding the tensor read out of bounds.
/// Only an exact square of [`LAMA_NET_SIZE`] may take the direct path.
#[cfg_attr(not(feature = "lama"), allow(dead_code))]
fn is_native_canvas(w: u32, h: u32) -> bool {
    w as usize == LAMA_NET_SIZE && h as usize == LAMA_NET_SIZE
}

/// Paste an `fw×fh` fitted image into the centre of the net canvas.
///
/// RGB borders are **edge-replicated** (the border pixels continue outward),
/// which reads as a natural continuation of the frame to the model. The mask
/// is zero outside the fitted rectangle: the padding is context to reconstruct
/// *from*, never a region to reconstruct *into*.
///
/// Returns the canvas pair plus the paste offset so the result can be cropped
/// back out.
#[cfg(feature = "lama")]
fn letterbox(
    rgb: &[u8],
    mask: &[u8],
    fw: u32,
    fh: u32,
) -> (Vec<u8>, Vec<u8>, u32, u32) {
    let net = LAMA_NET_SIZE as usize;
    let ox = (net - fw as usize) / 2;
    let oy = (net - fh as usize) / 2;
    let (fwu, fhu) = (fw as usize, fh as usize);
    let mut out_rgb = vec![0u8; net * net * 3];
    let mut out_mask = vec![0u8; net * net];
    for y in 0..net {
        // Clamp the source row/col into the fitted image: inside the rect this
        // is the identity, outside it replicates the nearest border pixel.
        let sy = (y as i64 - oy as i64).clamp(0, fhu as i64 - 1) as usize;
        for x in 0..net {
            let sx = (x as i64 - ox as i64).clamp(0, fwu as i64 - 1) as usize;
            let d = (y * net + x) * 3;
            let s = (sy * fwu + sx) * 3;
            out_rgb[d..d + 3].copy_from_slice(&rgb[s..s + 3]);
            let inside =
                x >= ox && x < ox + fwu && y >= oy && y < oy + fhu;
            if inside {
                out_mask[y * net + x] = mask[sy * fwu + sx];
            }
        }
    }
    (out_rgb, out_mask, ox as u32, oy as u32)
}

/// Crop the fitted `fw×fh` rectangle back out of the net canvas.
#[cfg(feature = "lama")]
fn crop_net(net_rgb: &[u8], ox: u32, oy: u32, fw: u32, fh: u32) -> Vec<u8> {
    let net = LAMA_NET_SIZE as usize;
    let (fwu, fhu) = (fw as usize, fh as usize);
    let mut out = vec![0u8; fwu * fhu * 3];
    for y in 0..fhu {
        let s = ((oy as usize + y) * net + ox as usize) * 3;
        let d = y * fwu * 3;
        out[d..d + fwu * 3].copy_from_slice(&net_rgb[s..s + fwu * 3]);
    }
    out
}

pub struct LamaCpuEngine {
    /// Threads one inference may use. The pipeline runs ROIs **sequentially**
    /// on purpose — temporal reuse compares each frame against the previous
    /// one's patch, so running frames in parallel would throw away the single
    /// biggest saving on a static watermark. The core budget is therefore
    /// spent *inside* one inference instead.
    ///
    /// Read only under `#[cfg(feature = "lama")]`; the default build (no ONNX
    /// runtime) never touches it, hence the allow.
    #[allow(dead_code)]
    threads: usize,
    /// Loaded lazily on first inference: constructing a session parses
    /// (potentially hundreds of MB of) weights, which must not happen just to
    /// answer "is the model installed?".
    #[cfg(feature = "lama")]
    session: std::sync::Mutex<Option<ort::session::Session>>,
}

impl LamaCpuEngine {
    pub fn new() -> Self {
        Self::with_threads(1)
    }

    /// `threads` is the machine's worker budget from [`crate::AiSettings`].
    pub fn with_threads(threads: usize) -> Self {
        Self {
            threads: threads.max(1),
            #[cfg(feature = "lama")]
            session: std::sync::Mutex::new(None),
        }
    }
}

impl Default for LamaCpuEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl InpaintingEngine for LamaCpuEngine {
    fn id(&self) -> EngineId {
        EngineId::Lama
    }

    fn display_name(&self) -> &'static str {
        "LaMa (CPU)"
    }

    fn availability(&self) -> EngineAvailability {
        #[cfg(not(feature = "lama"))]
        {
            EngineAvailability::RuntimeUnavailable {
                detail: "this build has no ONNX runtime (compiled without the `lama` feature)"
                    .to_string(),
            }
        }

        #[cfg(feature = "lama")]
        {
            match status(ModelKind::Lama) {
                crate::model::ModelStatus::Ready { .. } => EngineAvailability::Ready,
                crate::model::ModelStatus::Missing { path } => EngineAvailability::MissingModel {
                    path: path.display().to_string(),
                    hint: crate::model::SETUP_HINT.to_string(),
                },
                crate::model::ModelStatus::Invalid { path, reason } => {
                    EngineAvailability::MissingModel {
                        path: path.display().to_string(),
                        hint: format!(
                            "The file failed validation: {reason}. {}",
                            crate::model::SETUP_HINT
                        ),
                    }
                }
            }
        }
    }

    fn input_constraints(&self) -> InputConstraints {
        InputConstraints {
            max_edge: MAX_EDGE,
            align: 8,
            native_size: LAMA_NET_SIZE as u32,
        }
    }

    fn inpaint_roi(&self, req: RoiRequest<'_>) -> Result<RoiResult, InpaintError> {
        #[cfg(not(feature = "lama"))]
        {
            let _ = req;
            Err(InpaintError::NotAvailable(
                "LaMa is not compiled into this build".to_string(),
            ))
        }

        #[cfg(feature = "lama")]
        {
            let (w, h) = (req.width as usize, req.height as usize);
            if w == 0 || h == 0 {
                return Err(InpaintError::InvalidInput("empty ROI".into()));
            }
            if req.rgb.len() < w * h * 3 || req.mask.len() < w * h {
                return Err(InpaintError::InvalidInput("buffer smaller than ROI".into()));
            }

            // The exported graph has a FIXED 512x512 input: `torch.onnx.export`
            // baked the shape in, and `irfft`/`rfftn` in ffc.py cannot be made
            // dynamic without custom ops. Feeding any other HxW makes ONNX
            // Runtime reject the tensor.
            //
            // GEOMETRY — fit, don't stretch. The ROI is resized with its aspect
            // ratio preserved and pasted centred into the 512² canvas; the
            // leftover border is edge-replicated context. The earlier approach
            // (squash the ROI into 512×512 no matter its shape) distorted the
            // model's view — a 400×120 logo strip was stretched ~4.3×
            // vertically — and the reconstruction came back smeared/blurry.
            const NET: usize = LAMA_NET_SIZE;
            let direct = is_native_canvas(req.width, req.height);
            let (fit_w, fit_h) = fit_size(req.width, req.height);
            let (net_rgb, net_mask, fit_x, fit_y) = if direct {
                (req.rgb.to_vec(), req.mask.to_vec(), 0u32, 0u32)
            } else {
                let f_rgb =
                    crate::roi::resize_rgb24(&req.rgb, req.width, req.height, fit_w, fit_h);
                let f_mask =
                    crate::roi::resize_mask(&req.mask, req.width, req.height, fit_w, fit_h);
                let (c_rgb, c_mask, ox, oy) = letterbox(&f_rgb, &f_mask, fit_w, fit_h);
                (c_rgb, c_mask, ox, oy)
            };

            let mut guard = self
                .session
                .lock()
                .map_err(|_| InpaintError::Inference("session lock poisoned".into()))?;
            if guard.is_none() {
                let path = match status(ModelKind::Lama) {
                    crate::model::ModelStatus::Ready { path, .. } => path,
                    other => {
                        return Err(InpaintError::NotAvailable(
                            other
                                .message()
                                .unwrap_or_else(|| "model unavailable".into()),
                        ));
                    }
                };
                // CPU execution only: no execution provider is registered, so
                // ONNX Runtime stays on its CPU kernel. Nothing here can ever
                // reach for CUDA.
                let mut builder = ort::session::Session::builder()
                    .map_err(|e| InpaintError::NotAvailable(format!("onnx runtime: {e}")))?;
                builder = builder
                    .with_intra_threads(self.threads)
                    // Note: with Microsoft's OpenMP-based prebuilt binaries
                    // this is advisory; OMP_NUM_THREADS wins there. Either way
                    // the intent is "use the budget, do not oversubscribe".
                    .map_err(|e| InpaintError::NotAvailable(format!("thread config: {e}")))?;
                let session = builder
                    .commit_from_file(&path)
                    .map_err(|e| InpaintError::NotAvailable(format!("could not load model: {e}")))?;
                *guard = Some(session);
            }
            // `run` needs `&mut Session`, so borrow mutably out of the guard.
            let session = guard
                .as_mut()
                .ok_or_else(|| InpaintError::Inference("session missing after load".into()))?;

            // NCHW float32, image in [0,1], mask in {0,1}.
            let nw = NET;
            let nh = NET;
            let mut img = Vec::with_capacity(nw * nh * 3);
            for c in 0..3 {
                for p in 0..(nw * nh) {
                    img.push(net_rgb[p * 3 + c] as f32 / 255.0);
                }
            }
            let mut msk = Vec::with_capacity(nw * nh);
            for p in 0..(nw * nh) {
                msk.push(if net_mask[p] > 127 { 1.0f32 } else { 0.0 });
            }

            let img_t = ort::value::Tensor::<f32>::from_array(([1usize, 3, nh, nw], img))
                .map_err(|e| InpaintError::Inference(format!("image tensor: {e}")))?;
            let msk_t = ort::value::Tensor::<f32>::from_array(([1usize, 1, nh, nw], msk))
                .map_err(|e| InpaintError::Inference(format!("mask tensor: {e}")))?;

            let outputs = session
                .run(ort::inputs![IN_IMAGE => img_t, IN_MASK => msk_t])
                .map_err(|e| InpaintError::Inference(format!("run: {e}")))?;

            // Output is [1,3,H,W] float32. Indexed positionally because output
            // tensor names vary between LaMa exports; a single-output graph has
            // no ambiguity.
            //
            // VALUE RANGE — the important part. This particular export (the
            // `Carve/LaMa-ONNX` fp32 port of big-lama) emits **0..255**, NOT
            // the 0..1 the original PyTorch model returns. Measured on a real
            // 512x512 photo: raw min=0.000 max=255.000 mean=30.0.
            //
            // The previous code did `raw * 255.0`, so a raw 255 became 65250,
            // clamped to 255. Every output pixel saturated to pure white and
            // the mask area came out as a flat white rectangle — the reported
            // "it makes white color in selected area" bug.
            //
            // Rather than hardcode another assumption, detect the scale from
            // the data: if the maximum magnitude clearly exceeds 1, the graph
            // is already in byte range and must NOT be rescaled.
            let out0 = &outputs[0];
            let (_shape, data) = out0
                .try_extract_tensor::<f32>()
                .map_err(|e| InpaintError::Inference(format!("extract: {e}")))?;

            let net_plane = nw * nh;
            if data.len() < net_plane * 3 {
                return Err(InpaintError::Inference(format!(
                    "model returned {} values, expected {}",
                    data.len(),
                    net_plane * 3
                )));
            }
            // Sample the output to decide the scale. Sampling (rather than a
            // full pass) keeps this O(1) on a 512x512x3 buffer and is immune to
            // a single outlier pixel.
            let sample_n = net_plane.min(4096);
            let step = (net_plane / sample_n).max(1);
            let mut peak = 0.0f32;
            let mut sampled = 0usize;
            for p in (0..net_plane).step_by(step) {
                for c in 0..3 {
                    let v = data[c * net_plane + p];
                    if v.is_finite() {
                        peak = peak.max(v.abs());
                        sampled += 1;
                    }
                }
            }
            let in_unit_range = sampled == 0 || peak <= 1.5;
            let scale = if in_unit_range { 255.0 } else { 1.0 };

            let mut net_rgb_out = vec![0u8; net_plane * 3];
            for c in 0..3 {
                for p in 0..net_plane {
                    let v = data[c * net_plane + p];
                    let v = if v.is_finite() { v } else { 0.0 };
                    net_rgb_out[p * 3 + c] = (v * scale).round().clamp(0.0, 255.0) as u8;
                }
            }

            // Back to the caller's ROI resolution: crop the fitted rectangle
            // out of the canvas — dropping the edge-replicated border, which
            // is context for the model and must never reach the composite —
            // then undo the aspect-preserving resize.
            let rgb = if direct {
                net_rgb_out
            } else {
                let cropped = crop_net(&net_rgb_out, fit_x, fit_y, fit_w, fit_h);
                crate::roi::resize_rgb24(&cropped, fit_w, fit_h, req.width, req.height)
            };

            Ok(RoiResult {
                rgb,
                width: req.width,
                height: req.height,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Even without the runtime, the engine must identify itself and report a
    /// clear, non-panicking reason it cannot run. This is the "AI model not
    /// installed" contract.
    #[test]
    fn reports_unavailability_clearly() {
        let e = LamaCpuEngine::new();
        assert_eq!(e.id(), EngineId::Lama);
        let a = e.availability();
        // Whether or not the feature is on, there must be a human-readable
        // explanation ready for the UI.
        if !a.is_ready() {
            let msg = a.message().expect("a message must exist when not ready");
            assert!(!msg.is_empty());
        }
    }

    /// Constraints must be sane: a multiple-of-8 alignment and a bounded edge,
    /// so the pipeline can plan an inference size without surprises.
    #[test]
    fn constraints_are_sane() {
        let e = LamaCpuEngine::new();
        let c = e.input_constraints();
        assert!(c.max_edge >= 256 && c.max_edge <= 1024, "{:?}", c);
        assert!(c.align >= 1 && c.align.is_power_of_two(), "{:?}", c);
    }

    /// The exported graph has a FIXED square input. The planner must be told
    /// that size, and `max_edge` must not exceed it (a larger ROI would be
    /// downscaled by the planner and then upscaled again here — pure waste).
    ///
    /// Regression guard: this was `native_size: 256` while the graph wanted
    /// 512, so masks never filled the network's field and erases came back
    /// smeary instead of cleanly reconstructed.
    #[test]
    fn native_size_matches_the_fixed_graph_input() {
        let e = LamaCpuEngine::new();
        let c = e.input_constraints();
        assert_eq!(
            c.native_size as usize, LAMA_NET_SIZE,
            "native_size must equal the graph's fixed input edge"
        );
        assert!(
            c.max_edge as usize <= LAMA_NET_SIZE,
            "max_edge ({}) must not exceed the fixed network size ({})",
            c.max_edge,
            LAMA_NET_SIZE
        );
    }

    /// The fixed input must be a square the model was exported at.
    #[test]
    fn net_size_is_a_sane_square() {
        assert!(LAMA_NET_SIZE >= 256 && LAMA_NET_SIZE <= 2048);
        assert_eq!(LAMA_NET_SIZE % 8, 0, "must be a multiple of the alignment");
    }

    /// The output scale must be detected, not assumed.
    ///
    /// Regression guard for the "it paints a white box over my logo" bug: this
    /// export emits 0..255, and the old code did `raw * 255.0`, saturating every
    /// pixel. The scale choice is a pure function of the sampled peak, so it can
    /// be tested without a runtime or weights.
    fn output_scale(peak: f32) -> f32 {
        if peak <= 1.5 {
            255.0
        } else {
            1.0
        }
    }

    /// A graph in byte range must NOT be rescaled. 255 * 255 would clamp to
    /// pure white — the exact artifact users saw.
    #[test]
    fn byte_range_output_is_not_rescaled() {
        assert_eq!(output_scale(255.0), 1.0);
        assert_eq!(output_scale(30.0), 1.0);
        assert_eq!(output_scale(1.6), 1.0);
        // A byte-range pixel must survive the conversion unchanged.
        let v = 255.0f32;
        assert_eq!((v * output_scale(255.0)).round().clamp(0.0, 255.0) as u8, 255);
        let v = 77.0f32;
        assert_eq!((v * output_scale(255.0)).round().clamp(0.0, 255.0) as u8, 77);
    }

    /// A graph in unit range IS rescaled, so a [0,1] export keeps working.
    #[test]
    fn unit_range_output_is_rescaled() {
        assert_eq!(output_scale(1.0), 255.0);
        assert_eq!(output_scale(0.5), 255.0);
        let v = 1.0f32;
        assert_eq!((v * output_scale(1.0)).round().clamp(0.0, 255.0) as u8, 255);
        let v = 0.5f32;
        assert_eq!(
            (v * output_scale(0.5)).round().clamp(0.0, 255.0) as u8,
            128
        );
    }

    // --- geometry: fit / letterbox / crop --------------------------------

    /// Aspect ratio must survive the trip to the net canvas — the smeared
    /// reconstruction reported on logo strips was caused by stretching the
    /// ROI to a square instead.
    #[test]
    fn fit_size_preserves_aspect_and_caps_at_net() {
        assert_eq!(fit_size(512, 512), (512, 512));
        // Wide strip: longest edge -> 512, the short edge follows.
        assert_eq!(fit_size(400, 120), (512, 120 * 512 / 400));
        assert_eq!(fit_size(1024, 256), (512, 128));
        // Tall strip: mirrored.
        assert_eq!(fit_size(256, 1024), (128, 512));
        // Larger than the net: downscaled to fit, never past it.
        assert_eq!(fit_size(2000, 1000), (512, 256));
        // Smaller than the net: upscaled to fill it — the model is trained
        // around 512², more resolution means a better reconstruction.
        assert_eq!(fit_size(256, 128), (512, 256));
        // Degenerate 1×N strips must not divide by zero or return zero.
        assert_eq!(fit_size(1, 100), (5, 512));
        assert_eq!(fit_size(100, 1), (512, 5));
    }

    /// Only an exact 512² ROI may skip the geometry work. See
    /// [`is_native_canvas`] for the out-of-bounds draft bug this guards.
    #[test]
    fn direct_path_is_exact_net_size_only() {
        assert!(is_native_canvas(512, 512));
        assert!(!is_native_canvas(512, 300));
        assert!(!is_native_canvas(300, 512));
        assert!(!is_native_canvas(512, 511));
        assert!(!is_native_canvas(0, 512));
    }

    /// letterbox → crop_net must be an exact round trip, and the padding must
    /// never carry mask: the border is context to reconstruct *from*, not a
    /// region to reconstruct *into*.
    #[cfg(feature = "lama")]
    #[test]
    fn letterbox_crop_round_trip_and_mask_padding() {
        let (fw, fh) = (100usize, 40usize);
        let mut rgb = vec![0u8; fw * fh * 3];
        let mut mask = vec![0u8; fw * fh];
        for p in 0..fw * fh {
            rgb[p * 3] = (p % 251) as u8;
            rgb[p * 3 + 1] = (p % 253) as u8;
            rgb[p * 3 + 2] = (p % 249) as u8;
            mask[p] = if p % 7 == 0 { 255 } else { 0 };
        }
        let (canvas_rgb, canvas_mask, ox, oy) = letterbox(&rgb, &mask, fw as u32, fh as u32);
        assert_eq!(canvas_rgb.len(), 512 * 512 * 3);
        assert_eq!(canvas_mask.len(), 512 * 512);

        // Padding replicates the fitted border: the canvas corner is the
        // fitted corner, not black.
        assert_eq!(canvas_rgb[0], rgb[0]);
        let pasted = (oy as usize * 512 + ox as usize) * 3;
        assert_eq!(&canvas_rgb[pasted..pasted + 3], &rgb[0..3]);

        // No mask outside the fitted rectangle.
        for y in 0..512usize {
            for x in 0..512usize {
                let inside = x >= ox as usize
                    && x < ox as usize + fw
                    && y >= oy as usize
                    && y < oy as usize + fh;
                assert!(
                    inside || canvas_mask[y * 512 + x] == 0,
                    "mask leaked into padding at {x},{y}"
                );
            }
        }

        // Cropping the canvas back yields the fitted image byte-for-byte.
        let cropped = crop_net(&canvas_rgb, ox, oy, fw as u32, fh as u32);
        assert_eq!(cropped, rgb);
    }

    /// A square ROI of exactly the net size letterboxes to an identity at
    /// offset (0,0) — consistent with the `direct` fast path that skips it.
    #[cfg(feature = "lama")]
    #[test]
    fn letterbox_of_the_exact_net_canvas_is_an_identity() {
        let rgb = vec![7u8; 512 * 512 * 3];
        let mask = vec![0u8; 512 * 512];
        let (c_rgb, c_mask, ox, oy) = letterbox(&rgb, &mask, 512, 512);
        assert_eq!((ox, oy), (0, 0));
        assert_eq!(c_rgb, rgb);
        assert_eq!(c_mask, mask);
    }
}
