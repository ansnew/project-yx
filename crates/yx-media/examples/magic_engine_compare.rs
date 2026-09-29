//! Controlled two-engine comparison on a real video frame.
//!
//! Runs the production [`yx_media::magic::render_preview`] twice with jobs
//! that are identical except for `engine` ("lama" vs "builtin_cpu"), and
//! writes both PNGs. Diffing them answers the question "is AI mode actually
//! running the AI engine?":
//!
//! * byte-identical outputs → the LaMa engine never engaged (fallback bug /
//!   feature not compiled in), which is exactly what users report as
//!   "AI remove and CPU remove are the same".
//! * different outputs → both engines ran; quality can then be judged.
//!
//! Usage:
//! ```text
//! MAGIC_SRC="C:/path/video.mp4" cargo run -p yx-media \
//!     --example magic_engine_compare --release
//! # add `--features yx-inpaint/lama` to include the real LaMa engine
//! ```
//!
//! Optional env: `MAGIC_ANCHOR` (seconds, default 5.0), `MAGIC_OUT` (dir,
//! default `target/debug-magic`), `MAGIC_RECT` ("x,y,w,h" normalized, default
//! covers the measured Gemini sparkle of the QA clip), `MAGIC_STRATEGY`
//! (`auto`, `existing`, or `temporal`, default `auto`).

use std::path::PathBuf;
use yx_media::magic::{MagicJob, MagicKeyframe, MagicStroke};

fn main() -> Result<(), String> {
    let source = PathBuf::from(
        std::env::var("MAGIC_SRC")
            .unwrap_or_else(|_| r"C:\Users\needy\Downloads\generate_a_video_that_s_me_tal.mp4".into()),
    );
    if !source.is_file() {
        return Err(format!("source not found: {}", source.display()));
    }
    let out_dir = PathBuf::from(
        std::env::var("MAGIC_OUT").unwrap_or_else(|_| "target/debug-magic".into()),
    );
    std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
    let anchor: f64 = std::env::var("MAGIC_ANCHOR")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5.0);
    let rect: [f64; 4] = match std::env::var("MAGIC_RECT") {
        Ok(s) => {
            let parts: Vec<f64> = s.split(',').filter_map(|p| p.trim().parse().ok()).collect();
            if parts.len() != 4 {
                return Err("MAGIC_RECT must be x,y,w,h (normalized)".into());
            }
            [parts[0], parts[1], parts[2], parts[3]]
        }
        // Measured Gemini sparkle in the QA clip (1280x720): x [1136,1184),
        // y [576,624). Small margin so the anti-aliased halo is inside too.
        _ => [0.880, 0.790, 0.052, 0.086],
    };

    // Report engine availability up front so a silent fallback cannot hide.
    let settings = yx_inpaint::AiSettings::probe();
    for id in [yx_inpaint::EngineId::Lama, yx_inpaint::EngineId::BuiltInCpu] {
        let avail = yx_inpaint::engine_for_with(id, &settings).availability();
        println!("availability [{:9}] {:?}", id.as_str(), avail);
    }

    let strategy = match std::env::var("MAGIC_STRATEGY").as_deref() {
        Ok("temporal") => yx_media::magic::MagicRestorationStrategy::Temporal,
        Ok("existing") => yx_media::magic::MagicRestorationStrategy::Existing,
        Ok("blur") => yx_media::magic::MagicRestorationStrategy::Blur,
        Ok("temporal") | Ok("temporal-textured") => {
            yx_media::magic::MagicRestorationStrategy::Temporal
        }
        _ => yx_media::magic::MagicRestorationStrategy::Auto,
    };
    println!(
        "restoration strategy: {}",
        match strategy {
            yx_media::magic::MagicRestorationStrategy::Auto => "auto",
            yx_media::magic::MagicRestorationStrategy::Existing => "existing",
            yx_media::magic::MagicRestorationStrategy::Temporal => "temporal",
            yx_media::magic::MagicRestorationStrategy::Blur => "blur",
        }
    );

    let make = |engine: &str| MagicJob {
        source: source.clone(),
        strokes: vec![MagicStroke {
            points: vec![],
            radius: 0.0,
            erase: false,
            rect: Some(rect),
        }],
        keyframes: vec![MagicKeyframe {
            t: 0.0,
            dx: 0.0,
            dy: 0.0,
            manual: true,
        }],
        anchor_time: anchor,
        feather: 0.01,
        expand: 0.010,
        accuracy: "medium".into(),
        strength: 1.0,
        scope_in: 0.0,
        scope_out: 0.0,
        engine: engine.into(),
        restoration_strategy: strategy,
        color_op: None,
        removal_mode: None,
        lama_ready: false,
    };

    let full_only = std::env::var("MAGIC_ONLY_FULL").as_deref() == Ok("1");
    if !full_only {
        for (name, engine) in [("out_lama.png", "lama"), ("out_builtin.png", "builtin_cpu")] {
            let job = make(engine);
            let t0 = std::time::Instant::now();
            yx_media::magic::render_preview(&job, &out_dir.join(name))?;
            println!("rendered {name} with engine={engine} in {:.1}s", t0.elapsed().as_secs_f64());
        }
    }

    // Optional full sidecar render (env MAGIC_FULL=1): the real, playable
    // result of the selected restoration strategy. `MAGIC_ONLY_FULL=1` avoids
    // preview child-process handles when diagnosing Windows pipe pressure.
    if std::env::var("MAGIC_FULL").as_deref() == Ok("1") {
        let job = make("lama");
        let t0 = std::time::Instant::now();
        let sidecar = out_dir.join("out_temporal.mp4");
        yx_media::magic::render_inpaint(&job, &sidecar, None, &|p, phase, detail| {
            println!("  [{phase:10}] {:5.1}% {}", p * 100.0, detail);
        })?;
        println!(
            "full sidecar rendered to {} in {:.1}s",
            sidecar.display(),
            t0.elapsed().as_secs_f64()
        );
    }

    println!("done — compare {} / {}", out_dir.join("out_lama.png").display(), out_dir.join("out_builtin.png").display());
    Ok(())
}
