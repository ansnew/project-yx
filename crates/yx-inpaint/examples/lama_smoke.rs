//! End-to-end smoke test for the LaMa ONNX engine against the REAL weights.
//!
//! This is the check that catches "the model is on disk but inference does not
//! actually work" — the failure mode that a size/checksum check cannot see
//! (a build with no ONNX runtime compiles fine and reports `Ready` for a
//! perfectly valid file, then fails at `inpaint_roi`).
//!
//! It runs TWO geometry cases:
//!
//! * 512×512 — the exact net canvas (the engine's `direct` fast path), and
//! * 512×192 — a wide strip that must take the aspect-preserving letterbox
//!   path. This is the shape of a real logo band; the old engine squashed it
//!   anisotropically and produced the smeary reconstruction users reported.
//!
//! Run with:
//!   cargo run -p yx-inpaint --features lama --example lama_smoke
//!
//! Exits non-zero on any failure so it can gate a release.

use std::time::Instant;

use yx_inpaint::{
    engine_for, EngineAvailability, EngineId, InpaintingEngine, RoiRequest, RoiResult,
};

fn main() {
    println!("=== LaMa end-to-end smoke test ===\n");

    let engine = engine_for(EngineId::Lama);

    // 1. Availability — the check that catches a runtime-less build.
    let availability = engine.availability();
    println!("availability : {availability:?}");
    match &availability {
        EngineAvailability::Ready => {}
        EngineAvailability::RuntimeUnavailable { detail } => {
            eprintln!("\nFAIL: ONNX runtime missing — {detail}");
            eprintln!("Rebuild with the `lama` feature (on by default for the desktop app).");
            std::process::exit(2);
        }
        EngineAvailability::MissingModel { path, hint } => {
            eprintln!("\nFAIL: model not found at {path}");
            eprintln!("{hint}");
            std::process::exit(3);
        }
        EngineAvailability::UnsupportedArch { detail } => {
            eprintln!("\nFAIL: unsupported architecture — {detail}");
            std::process::exit(4);
        }
    }

    // 2. Constraints — the graph's fixed input edge.
    let c = engine.input_constraints();
    println!(
        "constraints  : max_edge={} align={} native={}",
        c.max_edge, c.align, c.native_size
    );
    if c.native_size == 0 || c.align == 0 {
        eprintln!("\nFAIL: degenerate input constraints");
        std::process::exit(5);
    }

    // 3. Case A: the exact net canvas — the `direct` fast path.
    let w = c.native_size.min(512) as usize;
    let result_a = run_case(engine.as_ref(), w, w, "A (native square)");
    check_output(&result_a, "A");

    // 4. Case B: a wide strip ~2.7:1 — the letterbox path. The mask stays a
    //    square block centred in the ROI, so the reconstruction must bridge a
    //    real two-dimensional hole, not a stretched one.
    let result_b = run_case(engine.as_ref(), 512, 192, "B (letterbox strip)");
    check_output(&result_b, "B");

    println!("\nPASS — runtime loaded, weights loaded, both geometry paths produced a reconstruction.");
}

/// Build a synthetic gradient frame with a dead-centre red "logo" block, mask
/// it, and run one real inference.
fn run_case(engine: &dyn InpaintingEngine, w: usize, h: usize, label: &str) -> RoiResult {
    println!("\ncase {label}: inference on {w}x{h} ...");
    let mut rgb = vec![0u8; w * h * 3];
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) * 3;
            // A gradient plus a "logo" block we will mask out.
            rgb[i] = (x * 255 / w.max(1)) as u8;
            rgb[i + 1] = (y * 255 / h.max(1)) as u8;
            rgb[i + 2] = 128;
        }
    }
    // Opaque square in the middle = the thing to erase.
    let (cx, cy, s) = (w / 2, h / 2, (w / 6).max(8));
    for y in cy - s / 2..cy + s / 2 {
        for x in cx - s / 2..cx + s / 2 {
            let i = (y * w + x) * 3;
            rgb[i] = 250;
            rgb[i + 1] = 0;
            rgb[i + 2] = 0;
        }
    }
    let mut mask = vec![0u8; w * h];
    for y in cy - s / 2..cy + s / 2 {
        for x in cx - s / 2..cx + s / 2 {
            mask[y * w + x] = 255;
        }
    }

    let req = RoiRequest {
        rgb: &rgb,
        mask: &mask,
        width: w as u32,
        height: h as u32,
    };

    let t0 = Instant::now();
    let result = match engine.inpaint_roi(req) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("\nFAIL: inpaint_roi returned an error: {e:?}");
            std::process::exit(6);
        }
    };
    println!("case {label}: inference ok in {} ms", t0.elapsed().as_millis());
    result
}

/// Sanity gates shared by both geometry cases.
fn check_output(result: &RoiResult, label: &str) {
    let rw = result.width as usize;
    let rh = result.height as usize;
    if result.rgb.len() != rw * rh * 3 {
        eprintln!(
            "\nFAIL [{label}]: output buffer {} does not match {}x{}",
            result.rgb.len(),
            rw,
            rh
        );
        std::process::exit(7);
    }

    // The masked red block must no longer be pure red.
    let mid = ((rh / 2) * rw + rw / 2) * 3;
    let (r, g, b) = (result.rgb[mid], result.rgb[mid + 1], result.rgb[mid + 2]);
    println!("case {label}: centre pixel rgb({r}, {g}, {b})");
    if r > 200 && g < 60 && b < 60 {
        eprintln!(
            "\nFAIL [{label}]: the masked block is unchanged — the engine did not inpaint"
        );
        std::process::exit(8);
    }

    // Saturation guard — the "white box over my logo" regression. A blown-out
    // output is the signature of rescaling a byte-range graph (raw*255 on
    // 0..255 data). A correct reconstruction of a gradient must not be mostly
    // 255 (or 0).
    let total = rw * rh;
    let mut blown = 0usize;
    let mut saturated_pixels = 0usize;
    for p in 0..total {
        let (rr, gg, bb) = (
            result.rgb[p * 3],
            result.rgb[p * 3 + 1],
            result.rgb[p * 3 + 2],
        );
        if rr > 250 && gg > 250 && bb > 250 {
            blown += 1;
        }
        if (rr == 255 && gg == 255 && bb == 255) || (rr == 0 && gg == 0 && bb == 0) {
            saturated_pixels += 1;
        }
    }
    let blown_pct = 100.0 * blown as f32 / total as f32;
    let sat_pct = 100.0 * saturated_pixels as f32 / total as f32;
    println!("case {label}: near-white {blown_pct:.1}%, hard-saturated {sat_pct:.1}%");
    if blown_pct > 60.0 {
        eprintln!(
            "\nFAIL [{label}]: {blown_pct:.1}% of the output is pure white — the model output \
             is being rescaled incorrectly (a byte-range graph must not be multiplied by 255)."
        );
        std::process::exit(9);
    }
    if sat_pct > 60.0 {
        eprintln!(
            "\nFAIL [{label}]: {sat_pct:.1}% hard-saturated — output is not a reconstruction"
        );
        std::process::exit(10);
    }
}
