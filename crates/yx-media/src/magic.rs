//! Magic Remove / AI Eraser — brush-mask tracking + video inpainting.
//!
//! Pipeline (all FFmpeg CLI, no libav linking, mirroring the rest of yx-media):
//! 1. `track_mask` decodes grayscale proxy frames around the anchor, then
//!    template-tracks the brushed mask region forward/backward, emitting
//!    per-time translation keyframes (normalized offsets).
//! 2. `render_inpaint` decodes full-resolution RGB frames, rebuilds the
//!    feathered mask per frame from the strokes + keyframes, reconstructs the
//!    covered background (temporal samples from frames where the pixel was
//!    unmasked, with a boundary pull-in fallback), and encodes a sidecar clip.
//!
//! Everything is non-destructive: the source media is only ever read.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use yx_detect::command_ffmpeg;

use crate::{is_image_path, probe_media};

/// One brush pass over the monitor, in normalized source-frame coordinates
/// (`x` is a fraction of width, `y` of height; `radius` a fraction of height).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MagicStroke {
    pub points: Vec<[f64; 2]>,
    #[serde(default)]
    pub radius: f64,
    /// Eraser strokes carve back out of the mask.
    #[serde(default)]
    pub erase: bool,
    /// Optional axis-aligned rectangle in normalized coords `[x, y, w, h]`
    /// (top-left origin). When present it is rasterized instead of the brush
    /// points — this is the "Rectangle" selection tool. Used for logos and
    /// watermarks that are already rectangular, where brushing is slower.
    #[serde(default)]
    pub rect: Option<[f64; 4]>,
}

/// A region color transform ("Recolor") applied inside the mask.
///
/// Unlike the removal strategies (which reconstruct the background the mask
/// covered), a recolor leaves the pixels in place and shifts their color. It is
/// a *stateless, per-frame* operation — every output pixel depends only on the
/// current frame and the mask — so, like `StableBlurFiller`, it provably cannot
/// flicker: there is no frame-to-frame state that could drift.
///
/// The mapping is done in **CIE Lab** (perceptually uniform) rather than sRGB,
/// so "deep blue → light blue" lifts lightness and keeps hue/saturation
/// feeling natural instead of blowing out one channel. Only pixels inside the
/// feathered mask are touched; `from` (when set) further restricts the effect
/// to pixels near the source color with a soft membership falloff, so a blue
/// logo on white text shifts only the blue.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MagicColorOp {
    /// Source color (sRGB 0..255) to match. `None` transforms EVERY masked
    /// pixel toward `to`. When `Some`, only pixels within `tolerance` of this
    /// color are shifted (soft falloff), so unrelated colors in the mask stay.
    #[serde(default)]
    pub from: Option<[u8; 3]>,
    /// Target color (sRGB 0..255) matched pixels become.
    pub to: [u8; 3],
    /// Match softness as a fraction (0..1) of the Lab color distance. 0 = only
    /// exact matches; 1 = everything within a very broad neighborhood. Stored
    /// as a fraction and scaled to Lab units inside the engine.
    #[serde(default = "default_color_tolerance")]
    pub tolerance: f64,
    /// Blend of the matched→target mapping over the original (0..1).
    #[serde(default = "default_color_strength")]
    pub strength: f64,
}

fn default_color_tolerance() -> f64 {
    0.45
}
fn default_color_strength() -> f64 {
    1.0
}

/// Mask translation at time `t`: `dx`/`dy` are fractions of frame width/height
/// relative to the stroke coordinates (drawn at the anchor time, offset 0).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct MagicKeyframe {
    pub t: f64,
    pub dx: f64,
    pub dy: f64,
    #[serde(default)]
    pub manual: bool,
}

/// Sequence-level reconstruction strategy. This is deliberately separate from
/// the LaMa/built-in engine choice: temporal restoration needs frame order and
/// bounded history, which the single-ROI `yx-inpaint` trait does not expose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MagicRestorationStrategy {
    /// Preserve the historical behavior: LaMa when selected and available,
    /// otherwise the existing temporal/spatial fallback.
    Auto,
    /// Always use the existing temporal/spatial fallback.
    Existing,
    /// Use the bounded temporal background restorer. It uses the current outer
    /// ring plus a one-frame lookahead candidate, and reuses only stable fills.
    Temporal,
    /// Deterministic pyramid ("push-pull") fill. Carries NO state between
    /// frames and estimates nothing: every output pixel is a weighted average
    /// of pixels that already exist in the current frame. For non-negative
    /// weights summing to one, `|avg(a) - avg(b)| <= max|a - b|`, so the repair
    /// provably cannot change more between two frames than the source does.
    /// This is the guaranteed-no-flicker mode — the filled area is smooth
    /// rather than textured, which is the deliberate trade.
    Blur,
}

impl MagicRestorationStrategy {
    fn parse(value: Option<&str>) -> Self {
        match value.unwrap_or("blur").to_ascii_lowercase().as_str() {
            "existing" | "legacy" | "builtin" => Self::Existing,
            "blur" | "stable" | "stable_blur" | "stable-blur" | "pyramid" => Self::Blur,
            // Textured temporal reconstruction, explicitly opted in. Kept as a
            // selectable mode for users who want detail over absolute stability.
            "temporal-textured" | "temporal_texture" | "textured" => Self::Temporal,
            // Everything else — `auto`, the old `temporal` default, and any
            // unrecognised value — upgrades to the guaranteed-no-flicker path.
            // Users reporting flicker must not keep landing on the estimator.
            "auto" | "temporal" | "temporal_background" | "temporal-background" => {
                Self::Blur
            }
            "ai" | "lama" | "single_frame" | "single-frame" => Self::Auto,
            _ => Self::Blur,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Existing => "existing",
            Self::Temporal => "temporal",
            Self::Blur => "blur",
        }
    }
}

/// The one-click "Magic Removal" menu choice.
///
/// The panel presents exactly three options and one button; this enum is the
/// whole of that decision. Everything else (which engine, which restoration
/// strategy, whether tracking is worth it) is derived from it, so the simple
/// UI and the render path can never disagree about what "AI Erase" means.
///
/// Kept deliberately separate from [`MagicRestorationStrategy`] and
/// `MagicJob::engine`: those two are the *advanced* knobs and stay fully
/// honoured for projects that set them explicitly. `removalMode` is only a
/// shortcut that expands into them (see [`resolve_removal_mode`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MagicRemovalMode {
    /// Best available, silently: AI when the model is installed, otherwise the
    /// smart blur. Never fails, never nags.
    Auto,
    /// Smart blur — rebuild the masked area from the surrounding footage as a
    /// smooth, level-matched patch. No model, no download, and provably
    /// flicker-free (see [`StableBlurFiller`]). The logo is gone because the
    /// patch carries the scene's own colour and lighting.
    Blur,
    /// AI erase — neural inpainting removes the object and reconstructs the
    /// background completely. Needs the model; degrades with a visible notice
    /// when it is missing rather than pretending to have run.
    Ai,
}

impl MagicRemovalMode {
    /// Parse from the `removalMode` effect param. Empty / unknown yields
    /// `None`, which means "no shortcut — use the explicit engine + strategy",
    /// i.e. exactly the behaviour legacy projects already have.
    pub fn parse(value: Option<&str>) -> Option<Self> {
        match value.unwrap_or("").trim().to_ascii_lowercase().as_str() {
            "auto" | "best" => Some(Self::Auto),
            "blur" | "smart-blur" | "smart_blur" | "smartblur" => Some(Self::Blur),
            "ai" | "erase" | "ai-erase" | "ai_erase" | "inpaint" => Some(Self::Ai),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Blur => "blur",
            Self::Ai => "ai",
        }
    }
}

/// Expand a menu choice into the concrete engine + sequence strategy the
/// render path actually uses.
///
/// Pure and total, so it is unit-testable without a model on disk and the
/// frontend can mirror it exactly. `lama_ready` is the cheap availability
/// probe (never loads weights).
///
/// * `Blur` → built-in engine + [`MagicRestorationStrategy::Blur`]. Always
///   available; the guaranteed-no-flicker path.
/// * `Ai`   → LaMa + [`MagicRestorationStrategy::Auto`]. Requested
///   unconditionally: if the model is absent the renderer reports why and
///   falls back, which is the honest behaviour for a button labelled "AI".
/// * `Auto` → LaMa when it can actually run, else the blur path.
pub fn resolve_removal_mode(
    mode: MagicRemovalMode,
    lama_ready: bool,
) -> (&'static str, MagicRestorationStrategy) {
    match mode {
        MagicRemovalMode::Blur => ("builtin_cpu", MagicRestorationStrategy::Blur),
        MagicRemovalMode::Ai => ("lama", MagicRestorationStrategy::Auto),
        MagicRemovalMode::Auto => {
            if lama_ready {
                ("lama", MagicRestorationStrategy::Auto)
            } else {
                ("builtin_cpu", MagicRestorationStrategy::Blur)
            }
        }
    }
}

/// Cheap "can LaMa run here?" probe. Never loads the weights.
fn lama_available() -> bool {
    yx_inpaint::engine_for(yx_inpaint::EngineId::Lama)
        .availability()
        .is_ready()
}

/// A fully-specified Magic Remove job (parsed from filter params).
#[derive(Debug, Clone)]
pub struct MagicJob {
    pub source: PathBuf,
    pub strokes: Vec<MagicStroke>,
    pub keyframes: Vec<MagicKeyframe>,
    /// Media time (seconds) where the strokes were drawn.
    pub anchor_time: f64,
    /// Edge softness, fraction of frame height.
    pub feather: f64,
    /// Mask dilation, fraction of frame height.
    pub expand: f64,
    /// "low" | "medium" | "high".
    pub accuracy: String,
    /// 0..1 blend of the reconstructed background over the original.
    pub strength: f64,
    /// Clip-scoped work window in source seconds: only this range of the
    /// media is tracked and rendered into the sidecar (sidecar t=0 is
    /// `scope_in`). `scope_out <= scope_in` means "whole media" — the shape
    /// legacy (unscoped) sidecars and params keep.
    pub scope_in: f64,
    pub scope_out: f64,
    /// Which reconstruction backend to use, as a canonical
    /// [`yx_inpaint::EngineId`] string ("lama" | "builtin_cpu").
    /// Stored canonicalised so an unrecognised value cannot fork the cache
    /// into a dozen equivalent entries.
    pub engine: String,
    /// Sequence-level restoration policy. Kept separate from `engine` so the
    /// existing LaMa and built-in paths remain available as fallbacks.
    pub restoration_strategy: MagicRestorationStrategy,
    /// Optional region color transform. When `Some`, the job is a **Recolor**
    /// (shift the masked pixels' color) rather than a background removal, and
    /// `restoration_strategy` / `engine` are ignored for rendering. Recolor is
    /// stateless and therefore flicker-free by construction.
    pub color_op: Option<MagicColorOp>,
    /// The one-click menu choice this job came from, if any. `None` means the
    /// caller set `engine` / `restoration_strategy` directly (every project
    /// written before the simple menu existed).
    pub removal_mode: Option<MagicRemovalMode>,
    /// Whether the AI engine could actually run when the job was parsed. Only
    /// meaningful for `removal_mode == Some(Ai | Auto)`; it exists so that
    /// *installing the model later* invalidates a sidecar rendered by the
    /// degraded path instead of silently reusing it.
    pub lama_ready: bool,
}

impl MagicJob {
    /// The requested engine. Unrecognised values resolve to the built-in one,
    /// so hand-edited or legacy params degrade instead of failing.
    pub fn engine_id(&self) -> yx_inpaint::EngineId {
        yx_inpaint::EngineId::parse(&self.engine).unwrap_or_else(yx_inpaint::EngineId::default_id)
    }
}

impl MagicJob {
    /// True when the job is bounded to a sub-range of the source media.
    pub fn is_scoped(&self) -> bool {
        self.scope_out > self.scope_in + 1e-3
    }

    /// Source-media seconds covered by the job (full duration when unscoped).
    fn window(&self, media_duration: f64) -> (f64, f64) {
        if self.is_scoped() {
            (self.scope_in, self.scope_out)
        } else {
            (0.0, media_duration)
        }
    }
}

impl MagicJob {
    pub fn from_params(
        source: &Path,
        params: &serde_json::Value,
        keyframes: Vec<MagicKeyframe>,
    ) -> Result<Self, String> {
        let strokes = params
            .get("strokes")
            .and_then(|v| serde_json::from_value::<Vec<MagicStroke>>(v.clone()).ok())
            .unwrap_or_default();
        if strokes.is_empty() {
            return Err("no mask strokes drawn".into());
        }
        let num = |k: &str, d: f64| -> f64 { params.get(k).and_then(|v| v.as_f64()).unwrap_or(d) };
        let accuracy = params
            .get("trackingAccuracy")
            .and_then(|v| v.as_str())
            .unwrap_or("medium")
            .to_string();
        let anchor_time = num("anchorTime", 0.0).max(0.0);
        // Clip-scoped work window (frontend stores the clip's in/out source
        // times). Degenerate ranges fall back to "whole media".
        let sin = num("scopeIn", 0.0).max(0.0);
        let sout = num("scopeOut", 0.0).max(0.0);
        let (scope_in, scope_out) = if sout > sin + 1e-3 {
            (sin, sout)
        } else {
            (0.0, 0.0)
        };
        // Engine: canonicalised on the way in, so "AI", "LAMA" and "lama"
        // are all one cache entry, and junk is one too (the built-in one).
        let engine = params
            .get("engine")
            .and_then(|v| v.as_str())
            .and_then(yx_inpaint::EngineId::parse)
            .unwrap_or_else(yx_inpaint::EngineId::default_id)
            .as_str()
            .to_string();
        // New and legacy Magic jobs use the anti-flicker restorer by default.
        // `auto` remains an explicit opt-out for projects that need the exact
        // historical engine-selection behavior.
        let restoration_strategy = MagicRestorationStrategy::parse(
            params.get("restorationStrategy").and_then(|v| v.as_str()),
        );
        // --- One-click menu shortcut -------------------------------------
        //
        // When the panel's simple menu set `removalMode`, it wins over the
        // explicit engine/strategy pair: the menu is the user's whole intent,
        // and the two knobs are just how it expands. When the key is absent or
        // empty (advanced edits, and every project saved before the menu
        // existed) the explicit values are kept byte-for-byte, so old projects
        // render exactly as they did.
        let removal_mode = MagicRemovalMode::parse(
            params.get("removalMode").and_then(|v| v.as_str()),
        );
        let lama_ready = match removal_mode {
            Some(MagicRemovalMode::Blur) => false,
            Some(_) => lama_available(),
            None => false,
        };
        let (engine, restoration_strategy) = match removal_mode {
            None => (engine, restoration_strategy),
            Some(mode) => {
                let (eng, strat) = resolve_removal_mode(mode, lama_ready);
                (eng.to_string(), strat)
            }
        };
        // A Recolor job ships its transform here. `from_params` is forgiving:
        // a malformed color op is dropped (treated as a normal removal) rather
        // than failing the whole job, so a hand-edited or legacy project never
        // errors out purely on a color preset.
        let color_op: Option<MagicColorOp> = params
            .get("colorOp")
            .and_then(|v| serde_json::from_value::<MagicColorOp>(v.clone()).ok());
        Ok(Self {
            source: source.to_path_buf(),
            strokes,
            keyframes,
            anchor_time,
            feather: num("feather", 0.008).clamp(0.0, 0.05),
            // Default expansion. Anti-aliased logo edges (and the halos left
            // by compression) extend several pixels past the literal stroke:
            // 0.004 of frame height ≈ 3px at 720p, which left those rings
            // visibly in place ("it can't completely remove the logo").
            // 0.010 ≈ 7-8px at 720p covers the typical anti-alias + halo band
            // without eating meaningful context.
            expand: num("expand", 0.010).clamp(0.0, 0.02),
            accuracy,
            strength: num("removalStrength", 100.0).clamp(0.0, 100.0) / 100.0,
            scope_in,
            scope_out,
            engine,
            restoration_strategy,
            color_op,
            removal_mode,
            lama_ready,
        })
    }

    /// Stable hash for the sidecar cache key.
    pub fn cache_hash(&self, include_keyframes: bool) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        // BUMP THIS ON EVERY CHANGE TO THE RECONSTRUCTION ALGORITHM.
        // `magic_remove_render` skips rendering whenever the cache file already
        // exists, so an algorithm change that leaves this string alone is
        // silently never seen by the user: they press Remove, get the cached
        // OLD video back, and reasonably conclude the fix did not work.
        // v7: Blur (state-free pyramid fill) becomes the default; legacy
        // `temporal`/`auto` values upgrade to it so existing projects stop
        // flickering without the user changing anything. Textured temporal is
        // still reachable via the explicit `temporal-textured` value.
        // v8: Magic Removal gains a Recolor operation (stateless, flicker-free
        // region color transform in CIE Lab — "deep blue → light blue" and
        // arbitrary from→to mappings with a soft color match). A recolor job is
        // a distinct result from a removal with the same mask, and its
        // `colorOp` fields are part of the key, so bumping also invalidates
        // cached renders that predate the feature.
        // v7: Blur (state-free pyramid fill) becomes the default; legacy
        // `temporal`/`auto` values upgrade to it so existing projects stop
        // flickering without the user changing anything. Textured temporal is
        // still reachable via the explicit `temporal-textured` value.
        // v6: continuous temporal propagation + depth-aware level pinning
        // (the "visible box" fix), plus the state-free `blur` strategy.
        // v5: the LaMa engine changed geometry (aspect-preserving letterbox
        // instead of a 512×512 anisotropic squash) and the default mask
        // expansion was raised.
        // v9: the simple "Magic Removal" menu (`removalMode`) can steer the
        // engine + strategy. Bumping invalidates sidecars rendered before the
        // shortcut existed so a project that now says "AI Erase" cannot be
        // served the old blur result from the cache.
        "magic_v9".hash(&mut h);
        self.source.display().to_string().hash(&mut h);
        for s in &self.strokes {
            for p in &s.points {
                ((p[0] * 4096.0).round() as i64).hash(&mut h);
                ((p[1] * 4096.0).round() as i64).hash(&mut h);
            }
            ((s.radius * 4096.0).round() as i64).hash(&mut h);
            s.erase.hash(&mut h);
            if let Some(rect) = s.rect {
                true.hash(&mut h);
                for value in rect {
                    ((value * 4096.0).round() as i64).hash(&mut h);
                }
            } else {
                false.hash(&mut h);
            }
        }
        if include_keyframes {
            for k in &self.keyframes {
                ((k.t * 1000.0).round() as i64).hash(&mut h);
                ((k.dx * 8192.0).round() as i64).hash(&mut h);
                ((k.dy * 8192.0).round() as i64).hash(&mut h);
            }
        }
        ((self.anchor_time * 1000.0).round() as i64).hash(&mut h);
        ((self.feather * 4096.0).round() as i64).hash(&mut h);
        ((self.expand * 4096.0).round() as i64).hash(&mut h);
        self.accuracy.hash(&mut h);
        ((self.strength * 100.0).round() as i64).hash(&mut h);
        // The scope bounds the rendered window, so it is part of the result
        // identity: same mask on a different clip range = a different sidecar.
        ((self.scope_in * 1000.0).round() as i64).hash(&mut h);
        ((self.scope_out * 1000.0).round() as i64).hash(&mut h);
        // Changing the engine or sequence strategy changes the pixels, so both
        // must change the key. This also prevents old sidecars being reused
        // after switching between per-frame and temporal restoration.
        self.engine.hash(&mut h);
        self.restoration_strategy.as_str().hash(&mut h);
        // The menu choice itself, plus whether the AI engine was actually
        // runnable. The second half matters: `removalMode: "ai"` on a machine
        // without the model degrades to the fallback, and installing the model
        // afterwards must produce a *different* key — otherwise the degraded
        // render is reused forever and the newly installed AI never runs.
        if let Some(m) = self.removal_mode {
            m.as_str().hash(&mut h);
            self.lama_ready.hash(&mut h);
        }
        // A recolor job is a different result than a removal with the same
        // mask, and a different `to`/`from`/strength is a different render.
        // `f64` is not `Hash`, so encode the floats at the resolution we
        // actually honour.
        if let Some(c) = &self.color_op {
            true.hash(&mut h);
            c.to.hash(&mut h);
            c.from.hash(&mut h);
            ((c.tolerance * 1000.0).round() as i64).hash(&mut h);
            ((c.strength * 1000.0).round() as i64).hash(&mut h);
        } else {
            false.hash(&mut h);
        }
        h.finish()
    }
}

fn cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false)
}

/* ------------------------------------------------------------------ */
/* Region tracking (Blur tool auto-track)                              */
/* ------------------------------------------------------------------ */

/// Blur tool auto-track input: the rectangular region (normalized center +
/// size) at the anchor, plus the clip-scoped source window.
#[derive(Debug, Clone)]
pub struct RegionTrackParams {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    /// Clip-local source time where the region currently sits.
    pub anchor_time: f64,
    pub scope_in: f64,
    pub scope_out: f64,
    pub accuracy: String,
}

/// Template-track the content under a rectangular region across the clip
/// (same SAD machinery as the Magic Remove mask tracker) and return
/// translation keyframes — `dx`/`dy` are normalized offsets from the anchor
/// position, `t` is clip-local source time (0 = scope start). The caller
/// stores them as position keyframes `x = anchorX + dx, y = anchorY + dy`.
pub fn track_region(
    source: &Path,
    p: &RegionTrackParams,
    cancel: Option<&AtomicBool>,
    progress: &dyn Fn(f64, &str),
) -> Result<Vec<MagicKeyframe>, String> {
    if is_image_path(source) {
        return Ok(vec![]);
    }
    let info = probe_media(source).map_err(|e| e.to_string())?;
    if !info.has_video || info.width < 8 || info.height < 8 {
        return Err("source has no video track".into());
    }
    let fps = if info.frame_rate > 0.1 {
        info.frame_rate
    } else {
        30.0
    };
    let total = info.duration.max(0.1);
    let total_frames = ((total * fps).ceil() as i64).max(1);
    let scope_in = p.scope_in.max(0.0);
    let scope_out = if p.scope_out > scope_in + 1e-3 {
        p.scope_out.min(total)
    } else {
        total
    };
    let start_idx = ((scope_in * fps).floor() as i64).clamp(0, total_frames - 1);
    let end_idx = ((scope_out * fps).ceil() as i64).clamp(start_idx + 1, total_frames);
    let anchor_local = p.anchor_time.clamp(0.0, scope_out - scope_in);
    let anchor_abs = scope_in + anchor_local;
    let anchor_idx = ((anchor_abs * fps).round() as i64).clamp(start_idx, end_idx - 1);
    let (tw, th) = track_scale(info.width, info.height);
    let (radius, coarse) = search_window(&p.accuracy);
    let back_window: i64 = ((45.0 * fps).round() as i64)
        .min(anchor_idx - start_idx)
        .max(0);

    let mut reader = FrameReader::spawn(
        source,
        &["-ss", &format!("{anchor_abs:.3}")],
        "gray",
        Some((tw, th)),
    )?;
    let mut gray = Vec::new();
    if !reader.next_frame(&mut gray)? {
        return Err("could not decode anchor frame".into());
    }
    if cancelled(cancel) {
        return Err("cancelled".into());
    }

    // Template: pixels sampled on a stride inside the region rect (keeps the
    // SAD cost flat for huge regions) at the anchor frame.
    let tw_i = tw as usize;
    let th_i = th as usize;
    let x0 = ((p.x - p.w / 2.0).clamp(0.0, 1.0) * tw as f64).round() as usize;
    let y0 = ((p.y - p.h / 2.0).clamp(0.0, 1.0) * th as f64).round() as usize;
    let x1 = ((p.x + p.w / 2.0).clamp(0.0, 1.0) * tw as f64).round() as usize;
    let y1 = ((p.y + p.h / 2.0).clamp(0.0, 1.0) * th as f64).round() as usize;
    let rx = x1.saturating_sub(x0).max(2);
    let ry = y1.saturating_sub(y0).max(2);
    let stride = ((rx * ry) as f64 / 2500.0).sqrt().ceil().max(1.0) as usize;
    let mut pos: Vec<(usize, usize)> = Vec::new();
    let mut tpl: Vec<u8> = Vec::new();
    let mut y = y0;
    while y < y1.min(th_i) {
        let mut x = x0;
        while x < x1.min(tw_i) {
            pos.push((x, y));
            tpl.push(gray[y * tw_i + x]);
            x += stride;
        }
        y += stride;
    }
    if pos.len() < 24 {
        return Err("region is too small to track — make the blur region larger".into());
    }

    let mut offsets: HashMap<i64, (i64, i64)> = HashMap::new();
    offsets.insert(anchor_idx, (0, 0));

    // Forward pass (same confidence-refresh scheme as the mask tracker).
    let mut off = (0i64, 0i64);
    let mut idx = anchor_idx;
    let mut refresh = tpl.clone();
    let mut since_refresh = 0usize;
    while reader.next_frame(&mut gray)? {
        idx += 1;
        if cancelled(cancel) {
            return Err("cancelled".into());
        }
        off = track_step(&refresh, &pos, tw_i, th_i, &gray, off, radius, coarse);
        offsets.insert(idx, off);
        let cur_sad = sad_at(&refresh, &pos, tw_i, th_i, &gray, off.0, off.1);
        let conf = (pos.len() as u64) * 12;
        since_refresh += 1;
        if cur_sad < conf && since_refresh > (fps * 1.5).round() as usize {
            for (i, &(px, py)) in pos.iter().enumerate() {
                let nx = px as i64 + off.0;
                let ny = py as i64 + off.1;
                if nx >= 0 && ny >= 0 && nx < tw as i64 && ny < th as i64 {
                    refresh[i] = gray[ny as usize * tw_i + nx as usize];
                }
            }
            since_refresh = 0;
        }
        progress(
            ((idx - anchor_idx) as f64 / (end_idx - anchor_idx).max(1) as f64 * 0.5).min(0.5),
            "tracking",
        );
        if idx + 1 >= end_idx {
            break;
        }
    }
    let fwd_end = idx;
    drop(reader);

    // Backward pass over a bounded window (ring buffer of proxy frames).
    if back_window > 0 {
        let win_start_t = ((anchor_idx - back_window) as f64 / fps).max(0.0);
        let mut reader = FrameReader::spawn(
            source,
            &[
                "-ss",
                &format!("{win_start_t:.3}"),
                "-t",
                &format!("{:.3}", anchor_abs - win_start_t + 0.05),
            ],
            "gray",
            Some((tw, th)),
        )?;
        let mut ring: Vec<Vec<u8>> = Vec::with_capacity(back_window as usize + 1);
        let mut gray = Vec::new();
        while reader.next_frame(&mut gray)? {
            if cancelled(cancel) {
                return Err("cancelled".into());
            }
            ring.push(gray.clone());
            if ring.len() > (back_window + 1) as usize {
                ring.remove(0);
            }
        }
        drop(reader);
        let expected = (back_window + 1) as usize;
        while ring.len() > expected {
            ring.pop();
        }
        let mut off = (0i64, 0i64);
        let mut fi = anchor_idx;
        for frame in ring.iter().rev() {
            offsets.insert(fi, off);
            if fi == 0 {
                break;
            }
            fi -= 1;
            off = track_step(&tpl, &pos, tw_i, th_i, frame, off, radius, coarse);
        }
        if !ring.is_empty() {
            offsets.insert(fi, off);
        }
        progress(0.5, "tracking");
    }

    // Decimate to ~8 Hz, emit as clip-local times (scope start = 0).
    let sample_every = ((fps / 8.0).round() as i64).max(1);
    let mut kf: Vec<MagicKeyframe> = Vec::new();
    let mut sorted: Vec<(i64, (i64, i64))> = offsets.into_iter().collect();
    sorted.sort_by_key(|(i, _)| *i);
    for (i, (dx, dy)) in sorted.iter() {
        if *i % sample_every == 0 || *i == anchor_idx || *i == start_idx || *i == fwd_end {
            kf.push(MagicKeyframe {
                t: (*i as f64 / fps) - scope_in,
                dx: *dx as f64 / tw as f64,
                dy: *dy as f64 / th as f64,
                manual: false,
            });
        }
    }
    kf.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
    kf.dedup_by(|a, b| (b.t - a.t).abs() < 1e-4);
    progress(1.0, "tracking");
    Ok(kf)
}

/* ------------------------------------------------------------------ */
/* Mask rasterization                                                  */
/* ------------------------------------------------------------------ */

fn stamp_circle(mask: &mut [bool], w: usize, h: usize, cx: f64, cy: f64, r: i64, val: bool) {
    if r <= 0 || w == 0 || h == 0 {
        return;
    }
    let x0 = (cx - r as f64).floor().max(0.0) as usize;
    let x1 = ((cx + r as f64).ceil() as usize).min(w - 1);
    let y0 = (cy - r as f64).floor().max(0.0) as usize;
    let y1 = ((cy + r as f64).ceil() as usize).min(h - 1);
    let r2 = (r as f64) * (r as f64);
    for y in y0..=y1 {
        let dy = y as f64 - cy;
        for x in x0..=x1 {
            let dx = x as f64 - cx;
            if dx * dx + dy * dy <= r2 {
                mask[y * w + x] = val;
            }
        }
    }
}

/// Rasterize strokes into a binary mask at the given size, translated by
/// (`dx`, `dy`) fractions of width/height.
pub fn rasterize_mask(strokes: &[MagicStroke], w: usize, h: usize, dx: f64, dy: f64) -> Vec<bool> {
    let mut mask = vec![false; w * h];
    for s in strokes {
        // Rectangle selection: fill (or, if `erase`, clear) the whole rectangle.
        // It is rasterized up front so expansion/feather still apply to it.
        if let Some(rect) = s.rect {
            let val = !s.erase;
            let clamp = |v: f64| v.max(0.0).min(1.0);
            let x0 = (clamp(rect[0]) * w as f64).floor() as usize;
            let y0 = (clamp(rect[1]) * h as f64).floor() as usize;
            let x1 = (clamp(rect[0] + rect[2]) * w as f64).ceil() as usize;
            let y1 = (clamp(rect[1] + rect[3]) * h as f64).ceil() as usize;
            for y in y0..y1.min(h) {
                for x in x0..x1.min(w) {
                    mask[y * w + x] = val;
                }
            }
            continue;
        }
        let r = ((s.radius.max(0.0015)) * h as f64).round() as i64;
        let stamp = |mask: &mut [bool], px: f64, py: f64| {
            stamp_circle(mask, w, h, px, py, r, !s.erase);
        };
        if s.points.len() == 1 {
            let p = s.points[0];
            stamp(&mut mask, (p[0] + dx) * w as f64, (p[1] + dy) * h as f64);
            continue;
        }
        // Stamp circles densely along the polyline so fast strokes stay solid.
        let step = (r as f64 * 0.4).max(1.0);
        for pair in s.points.windows(2) {
            let (ax, ay) = ((pair[0][0] + dx) * w as f64, (pair[0][1] + dy) * h as f64);
            let (bx, by) = ((pair[1][0] + dx) * w as f64, (pair[1][1] + dy) * h as f64);
            let len = ((bx - ax).powi(2) + (by - ay).powi(2)).sqrt();
            let n = (len / step).ceil().max(1.0) as usize;
            for i in 0..=n {
                let f = i as f64 / n as f64;
                stamp(&mut mask, ax + (bx - ax) * f, ay + (by - ay) * f);
            }
        }
    }
    mask
}

/// Separable box blur on a u8 alpha buffer (radius in px).
fn blur_u8(src: &[u8], w: usize, h: usize, radius: usize) -> Vec<u8> {
    if radius == 0 || w == 0 || h == 0 {
        return src.to_vec();
    }
    let r = radius as i64;
    let mut tmp = vec![0u8; w * h];
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let x0 = (x as i64 - r).max(0) as usize;
            let x1 = (x as i64 + r).min(w as i64 - 1) as usize;
            let count = (x1 - x0 + 1) as u32;
            let mut sum: u32 = 0;
            for k in x0..=x1 {
                sum += src[row + k] as u32;
            }
            tmp[row + x] = (sum / count) as u8;
        }
    }
    let mut out = vec![0u8; w * h];
    for x in 0..w {
        for y in 0..h {
            let y0 = (y as i64 - r).max(0) as usize;
            let y1 = (y as i64 + r).min(h as i64 - 1) as usize;
            let count = (y1 - y0 + 1) as u32;
            let mut sum: u32 = 0;
            for k in y0..=y1 {
                sum += tmp[k * w + x] as u32;
            }
            out[y * w + x] = (sum / count) as u8;
        }
    }
    out
}

fn dilate_bool(mask: &[bool], w: usize, h: usize, radius: usize) -> Vec<bool> {
    if radius == 0 {
        return mask.to_vec();
    }
    // Separable max filter.
    let mut tmp = mask.to_vec();
    for y in 0..h {
        let row = y * w;
        let row_v: Vec<bool> = tmp[row..row + w].to_vec();
        for x in 0..w {
            if row_v[x] {
                continue;
            }
            let x0 = x.saturating_sub(radius);
            let x1 = (x + radius).min(w - 1);
            if row_v[x0..=x1].iter().any(|v| *v) {
                tmp[row + x] = true;
            }
        }
    }
    // Seed the output from the horizontally-dilated buffer so the vertical
    // pass keeps those pixels too (true separable max).
    let mut out = tmp.clone();
    for x in 0..w {
        for y in 0..h {
            if tmp[y * w + x] {
                continue;
            }
            let y0 = y.saturating_sub(radius);
            let y1 = (y + radius).min(h - 1);
            if (y0..=y1).any(|yy| tmp[yy * w + x]) {
                out[y * w + x] = true;
            }
        }
    }
    out
}

/// Shift a single-channel plane by an integer pixel offset, leaving the
/// vacated border zeroed.
///
/// Written row-wise with `copy_from_slice` rather than a per-pixel loop.
/// The mask is re-shifted on EVERY frame whose tracked offset is non-zero —
/// i.e. the common case for a moving object — and the per-pixel version
/// measured **58 ms per buffer per frame at 4K** (116 ms for the alpha +
/// binary pair), which is more than the entire rest of the render. Rows are
/// contiguous, so a shift is one memmove per row.
///
/// Destination pixel (x, y) reads source (x - sx, y - sy), so only the
/// overlapping rectangle is copied and the rest stays zero.
fn shift_plane_into(src: &[u8], out: &mut [u8], w: usize, h: usize, sx: i64, sy: i64) {
    out.fill(0);
    if src.len() < w * h || out.len() < w * h {
        return;
    }
    let (wi, hi) = (w as i64, h as i64);
    let y0 = sy.max(0);
    let y1 = (sy + hi).min(hi);
    let x0 = sx.max(0);
    let x1 = (sx + wi).min(wi);
    if y1 <= y0 || x1 <= x0 {
        return; // shifted entirely out of frame
    }
    let len = (x1 - x0) as usize;
    let src_col = (x0 - sx) as usize;
    for y in y0..y1 {
        let srow = (y - sy) as usize;
        let d = y as usize * w + x0 as usize;
        let s = srow * w + src_col;
        out[d..d + len].copy_from_slice(&src[s..s + len]);
    }
}

/// `shift_plane_into` for the boolean mask. Same reasoning; `Vec<bool>` is a
/// bit-packed buffer, so the per-pixel version was even more branch-bound.
fn shift_plane_bool_into(src: &[bool], out: &mut [bool], w: usize, h: usize, sx: i64, sy: i64) {
    out.fill(false);
    if src.len() < w * h || out.len() < w * h {
        return;
    }
    let (wi, hi) = (w as i64, h as i64);
    let y0 = sy.max(0);
    let y1 = (sy + hi).min(hi);
    let x0 = sx.max(0);
    let x1 = (sx + wi).min(wi);
    if y1 <= y0 || x1 <= x0 {
        return;
    }
    let len = (x1 - x0) as usize;
    let src_col = (x0 - sx) as usize;
    for y in y0..y1 {
        let srow = (y - sy) as usize;
        let d = y as usize * w + x0 as usize;
        let s = srow * w + src_col;
        out[d..d + len].copy_from_slice(&src[s..s + len]);
    }
}

/* ------------------------------------------------------------------ */
/* Frame decoding helpers                                              */
/* ------------------------------------------------------------------ */

struct FrameReader {
    child: std::process::Child,
    stdout: std::process::ChildStdout,
    frame_bytes: usize,
}

impl FrameReader {
    fn spawn(
        src: &Path,
        input_opts: &[&str],
        pix_fmt: &str,
        scale: Option<(u32, u32)>,
    ) -> Result<Self, String> {
        Self::spawn_with_output_filters(src, input_opts, pix_fmt, scale, &[])
    }

    /// `output_filters` (e.g. `["-vf", "fps=8"]`) are appended after the
    /// scale block; never combine them with `scale`, or the second `-vf`
    /// would override the first.
    fn spawn_with_output_filters(
        src: &Path,
        input_opts: &[&str],
        pix_fmt: &str,
        scale: Option<(u32, u32)>,
        output_filters: &[&str],
    ) -> Result<Self, String> {
        let mut cmd = command_ffmpeg();
        // Input options (-ss/-t) must precede -i.
        if !input_opts.is_empty() {
            cmd.args(input_opts);
        }
        cmd.args(["-v", "error", "-nostdin", "-i"])
            .arg(src)
            .arg("-map")
            .arg("0:v:0");
        if let Some((tw, th)) = scale {
            cmd.args(["-vf", &format!("scale={tw}:{th}")]);
        }
        if !output_filters.is_empty() {
            cmd.args(output_filters);
        }
        // `-nostdin` means ffmpeg is explicitly told NOT to read stdin, so
        // handing it a pipe we immediately close allocated a Windows named-pipe
        // instance for nothing — one per decode. Named pipes are a limited,
        // process-wide resource: burning them here is what makes a later
        // `CreateProcess` fail with "All pipe instances are busy", which
        // surfaces to the user as Magic Remove refusing to run on a second
        // clip. `null` gives ffmpeg the same immediate EOF with no pipe.
        cmd.args(["-f", "rawvideo", "-pix_fmt", pix_fmt, "pipe:1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("ffmpeg decode spawn failed: {e}"))?;
        let stdout = child.stdout.take().ok_or("no ffmpeg stdout")?;
        let (tw, th) = scale.unwrap_or((0, 0));
        let frame_bytes = if scale.is_some() {
            (tw as usize) * (th as usize) * if pix_fmt == "gray" { 1 } else { 3 }
        } else {
            0
        };
        Ok(Self {
            child,
            stdout,
            frame_bytes,
        })
    }

    /// Read the next frame; `Ok(false)` at a CLEAN end of stream.
    fn next_frame(&mut self, buf: &mut Vec<u8>) -> Result<bool, String> {
        if self.frame_bytes == 0 {
            return Err("frame size unknown".into());
        }
        buf.resize(self.frame_bytes, 0);
        let mut filled = 0;
        while filled < self.frame_bytes {
            let n = self
                .stdout
                .read(&mut buf[filled..])
                .map_err(|e| format!("ffmpeg decode read failed: {e}"))?;
            if n == 0 {
                // EOF. `stderr` is nulled for the decoder, so the exit status
                // is the ONLY signal available — and without checking it a
                // decoder that died on corrupt media looked exactly like a
                // clean end of file. The render then produced a sidecar with
                // fewer frames than the clip has, i.e. a silently TRUNCATED
                // result the user would only notice as a frozen tail.
                return self.verify_exit().map(|()| false);
            }
            filled += n;
        }
        Ok(true)
    }

    /// Confirm the decoder actually succeeded after its stdout reached EOF.
    ///
    /// Called at most once per reader (the caller stops at the first EOF), and
    /// `Child::wait` caches the exit status, so the later `Drop` is harmless.
    fn verify_exit(&mut self) -> Result<(), String> {
        match self.child.wait() {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => Err(format!(
                "ffmpeg decode failed ({status}) — the source is corrupt or unreadable"
            )),
            Err(e) => Err(format!("ffmpeg decode wait failed: {e}")),
        }
    }
}

impl Drop for FrameReader {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Track-scale size preserving aspect (max 480 on the long edge, even dims).
fn track_scale(w: u32, h: u32) -> (u32, u32) {
    let long = w.max(h) as f64;
    let s = (480.0 / long).min(1.0);
    (
        ((w as f64 * s).round() as u32).max(2) & !1,
        ((h as f64 * s).round() as u32).max(2) & !1,
    )
}

fn search_window(accuracy: &str) -> (i64, i64) {
    match accuracy {
        "low" => (12, 2),
        "high" => (40, 1),
        _ => (24, 2),
    }
}

/* ------------------------------------------------------------------ */
/* Tracking                                                            */
/* ------------------------------------------------------------------ */

/// Sum-of-absolute-differences of the template region between two gray frames.
fn sad_at(
    tpl: &[u8],
    pos: &[(usize, usize)],
    w: usize,
    h: usize,
    cur: &[u8],
    ox: i64,
    oy: i64,
) -> u64 {
    let mut acc: u64 = 0;
    for (i, &(px, py)) in pos.iter().enumerate() {
        let nx = px as i64 + ox;
        let ny = py as i64 + oy;
        if nx < 0 || ny < 0 || nx >= w as i64 || ny >= h as i64 {
            acc += 255; // off-frame penalty
            continue;
        }
        let v = cur[ny as usize * w + nx as usize];
        acc += (v as i32 - tpl[i] as i32).unsigned_abs() as u64;
    }
    acc
}

/// Find the best translation of the template in `cur` around `prev_off`.
fn track_step(
    tpl: &[u8],
    pos: &[(usize, usize)],
    w: usize,
    h: usize,
    cur: &[u8],
    prev_off: (i64, i64),
    radius: i64,
    coarse_step: i64,
) -> (i64, i64) {
    // Coarse pass.
    let mut best = prev_off;
    let mut best_sad = u64::MAX;
    let mut oy = -radius;
    while oy <= radius {
        let mut ox = -radius;
        while ox <= radius {
            let sad = sad_at(tpl, pos, w, h, cur, prev_off.0 + ox, prev_off.1 + oy);
            if sad < best_sad {
                best_sad = sad;
                best = (prev_off.0 + ox, prev_off.1 + oy);
            }
            ox += coarse_step;
        }
        oy += coarse_step;
    }
    // Refine pass around the coarse best.
    let step = coarse_step.max(1);
    let mut refined = best;
    let mut oy = -step;
    while oy <= step {
        let mut ox = -step;
        while ox <= step {
            let sad = sad_at(tpl, pos, w, h, cur, best.0 + ox, best.1 + oy);
            if sad < best_sad {
                best_sad = sad;
                refined = (best.0 + ox, best.1 + oy);
            }
            ox += 1;
        }
        oy += 1;
    }
    refined
}

/// Template-track the mask from `anchor_time` across the whole clip.
///
/// Returns keyframes (normalized offsets) with ~8 Hz sampling plus boundary
/// extensions, ready for manual editing in the UI.
pub fn track_mask(
    job: &MagicJob,
    cancel: Option<&AtomicBool>,
    progress: &dyn Fn(f64, &str),
) -> Result<Vec<MagicKeyframe>, String> {
    if is_image_path(&job.source) {
        return Ok(vec![]);
    }
    let info = probe_media(&job.source).map_err(|e| e.to_string())?;
    if !info.has_video || info.width < 8 || info.height < 8 {
        return Err("source has no video track".into());
    }
    let fps = if info.frame_rate > 0.1 {
        info.frame_rate
    } else {
        30.0
    };
    let total_frames = ((info.duration.max(0.1) * fps).ceil() as i64).max(1);
    // Clip-scoped tracking: only walk frames inside the job's window.
    let (win_start_t, win_end_t) = job.window(info.duration.max(0.1));
    let start_idx = ((win_start_t * fps).floor() as i64).clamp(0, total_frames - 1);
    let end_idx = ((win_end_t * fps).ceil() as i64).clamp(start_idx + 1, total_frames);
    let anchor_idx = ((job.anchor_time * fps).round() as i64).clamp(start_idx, end_idx - 1);
    let (tw, th) = track_scale(info.width, info.height);
    let (radius, coarse) = search_window(&job.accuracy);
    // Bound the backward window so memory stays flat on long clips (~45 s)
    // and never walks before the scoped window start.
    let back_window: i64 = ((45.0 * fps).round() as i64)
        .min(anchor_idx - start_idx)
        .max(0);

    let mut reader = FrameReader::spawn(
        &job.source,
        &["-ss", &format!("{:.3}", job.anchor_time)],
        "gray",
        Some((tw, th)),
    )?;
    let mut gray = Vec::new();
    if !reader.next_frame(&mut gray)? {
        return Err("could not decode anchor frame".into());
    }
    if cancelled(cancel) {
        return Err("cancelled".into());
    }

    // Template: gray pixels under the mask at the anchor.
    let mask = rasterize_mask(&job.strokes, tw as usize, th as usize, 0.0, 0.0);
    let mut pos: Vec<(usize, usize)> = Vec::new();
    let mut tpl: Vec<u8> = Vec::new();
    for y in 0..th as usize {
        for x in 0..tw as usize {
            if mask[y * tw as usize + x] {
                pos.push((x, y));
                tpl.push(gray[y * tw as usize + x]);
            }
        }
    }
    if pos.len() < 24 {
        return Err("selected area is too small to track — brush a larger region".into());
    }

    let mut offsets: HashMap<i64, (i64, i64)> = HashMap::new();
    offsets.insert(anchor_idx, (0, 0));

    // Forward pass.
    let mut off = (0i64, 0i64);
    let mut idx = anchor_idx;
    let mut refresh: Vec<u8> = tpl.clone();
    let mut since_refresh = 0usize;
    while reader.next_frame(&mut gray)? {
        idx += 1;
        if cancelled(cancel) {
            return Err("cancelled".into());
        }
        off = track_step(
            &refresh,
            &pos,
            tw as usize,
            th as usize,
            &gray,
            off,
            radius,
            coarse,
        );
        offsets.insert(idx, off);
        // Periodic template refresh at the tracked position resists appearance
        // drift (lighting/rotation); only refresh on confident matches.
        let cur_sad = sad_at(
            &refresh,
            &pos,
            tw as usize,
            th as usize,
            &gray,
            off.0,
            off.1,
        );
        let conf = (pos.len() as u64) * 12;
        since_refresh += 1;
        if cur_sad < conf && since_refresh > (fps * 1.5).round() as usize {
            for (i, &(px, py)) in pos.iter().enumerate() {
                let nx = px as i64 + off.0;
                let ny = py as i64 + off.1;
                if nx >= 0 && ny >= 0 && nx < tw as i64 && ny < th as i64 {
                    refresh[i] = gray[ny as usize * tw as usize + nx as usize];
                }
            }
            since_refresh = 0;
        }
        let done = (idx - anchor_idx) as f64;
        progress(
            (done / (end_idx - anchor_idx).max(1) as f64 * 0.5).min(0.5),
            "tracking",
        );
        if idx - anchor_idx >= end_idx - anchor_idx {
            break;
        }
    }
    let fwd_end = idx;
    drop(reader);

    // Backward pass over a bounded window (ring buffer of proxy frames).
    if back_window > 0 {
        let win_start_t = ((anchor_idx - back_window) as f64 / fps).max(0.0);
        let mut reader = FrameReader::spawn(
            &job.source,
            &[
                "-ss",
                &format!("{win_start_t:.3}"),
                "-t",
                &format!("{:.3}", job.anchor_time - win_start_t + 0.05),
            ],
            "gray",
            Some((tw, th)),
        )?;
        let mut ring: Vec<Vec<u8>> = Vec::with_capacity(back_window as usize + 1);
        let mut gray = Vec::new();
        while reader.next_frame(&mut gray)? {
            if cancelled(cancel) {
                return Err("cancelled".into());
            }
            ring.push(gray.clone());
            if ring.len() > (back_window + 1) as usize {
                ring.remove(0);
            }
        }
        drop(reader);
        // Trim any overshoot past the anchor so the ring ends on it.
        let expected = (back_window + 1) as usize;
        while ring.len() > expected {
            ring.pop();
        }
        // Reverse over the ring ending at the anchor frame.
        let mut off = (0i64, 0i64);
        let mut fi = anchor_idx;
        for frame in ring.iter().rev() {
            // `frame` is anchor-(ring_len-1-k)…; only walk back while in range.
            offsets.insert(fi, off);
            if fi == 0 {
                break;
            }
            fi -= 1;
            // Track the template INTO the earlier frame from the current offset.
            off = track_step(
                &tpl,
                &pos,
                tw as usize,
                th as usize,
                frame,
                off,
                radius,
                coarse,
            );
        }
        // The last (earliest) frame's offset was computed but not yet stored.
        if !ring.is_empty() {
            offsets.insert(fi, off);
        }
        progress(0.5, "tracking");
    }

    // Decimate to ~8 Hz keyframes + constant extension to both ends.
    let sample_every = ((fps / 8.0).round() as i64).max(1);
    let mut kf: Vec<MagicKeyframe> = Vec::new();
    let mut sorted: Vec<(i64, (i64, i64))> = offsets.into_iter().collect();
    sorted.sort_by_key(|(i, _)| *i);
    for (i, (dx, dy)) in sorted.iter() {
        if *i % sample_every == 0 || *i == anchor_idx || *i == 0 || *i == fwd_end {
            kf.push(MagicKeyframe {
                t: *i as f64 / fps,
                dx: *dx as f64 / tw as f64,
                dy: *dy as f64 / th as f64,
                manual: false,
            });
        }
    }
    // Constant extensions outside the tracked range (the window start, not
    // necessarily media time 0 for clip-scoped jobs).
    if let Some(first) = sorted.first() {
        if first.0 > start_idx {
            kf.push(MagicKeyframe {
                t: start_idx as f64 / fps,
                dx: first.1 .0 as f64 / tw as f64,
                dy: first.1 .1 as f64 / th as f64,
                manual: false,
            });
        }
    }
    kf.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
    kf.dedup_by(|a, b| (b.t - a.t).abs() < 1e-4);
    progress(1.0, "tracking");
    Ok(kf)
}

/* ------------------------------------------------------------------ */
/* Inpainting render                                                   */
/* ------------------------------------------------------------------ */

/// Piecewise-linear offset at media time `t` (normalized fractions).
pub fn offset_at(keyframes: &[MagicKeyframe], t: f64) -> (f64, f64) {
    if keyframes.is_empty() {
        return (0.0, 0.0);
    }
    let mut kfs: Vec<&MagicKeyframe> = keyframes.iter().collect();
    kfs.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
    if t <= kfs[0].t {
        return (kfs[0].dx, kfs[0].dy);
    }
    if let Some(last) = kfs.last() {
        if t >= last.t {
            return (last.dx, last.dy);
        }
    }
    for pair in kfs.windows(2) {
        if t >= pair[0].t && t <= pair[1].t {
            let span = (pair[1].t - pair[0].t).max(1e-6);
            let f = (t - pair[0].t) / span;
            return (
                pair[0].dx + (pair[1].dx - pair[0].dx) * f,
                pair[0].dy + (pair[1].dy - pair[0].dy) * f,
            );
        }
    }
    (0.0, 0.0)
}

/// Pull-in fill for pixels with no temporal sample: average the nearest
/// unmasked colors along 8 rays (inverse-square weighted).
fn outer_ring_average(frame: &[u8], binary: &[bool], w: usize, h: usize) -> [u8; 3] {
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut found = false;
    for y in 0..h {
        for x in 0..w {
            if binary[y * w + x] {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
                found = true;
            }
        }
    }
    if !found {
        return [0, 0, 0];
    }
    let radius = 24usize;
    let xa = min_x.saturating_sub(radius);
    let ya = min_y.saturating_sub(radius);
    let xb = (max_x + radius + 1).min(w);
    let yb = (max_y + radius + 1).min(h);
    let mut sum = [0u64; 3];
    let mut count = 0u64;
    for y in ya..yb {
        for x in xa..xb {
            let p = y * w + x;
            if binary[p] {
                continue;
            }
            let o = p * 3;
            sum[0] += frame[o] as u64;
            sum[1] += frame[o + 1] as u64;
            sum[2] += frame[o + 2] as u64;
            count += 1;
        }
    }
    if count == 0 {
        [0, 0, 0]
    } else {
        [
            (sum[0] / count) as u8,
            (sum[1] / count) as u8,
            (sum[2] / count) as u8,
        ]
    }
}

fn spatial_fill_pixel(
    frame: &[u8],
    binary: &[bool],
    w: usize,
    h: usize,
    x: usize,
    y: usize,
    max_dist: i64,
) -> ([u8; 3], i64) {
    // Returns the reconstructed colour plus the SHORTEST ray distance to an
    // unmasked sample, or -1 when no ray found one.
    //
    // The depth matters: a level correction must fade out towards the mask
    // boundary. Near the edge the ray estimate already matches the immediate
    // neighbour, so shifting it would open a visible seam. Deep inside there
    // is no local evidence, and that is where the patch has to be pinned to
    // the surrounding level or it reads as a box.
    let dirs = [
        (1i64, 0i64),
        (-1, 0),
        (0, 1),
        (0, -1),
        (1, 1),
        (1, -1),
        (-1, 1),
        (-1, -1),
    ];
    let mut acc = [0f64; 3];
    let mut wsum = 0f64;
    let mut nearest = i64::MAX;
    for &(dx, dy) in &dirs {
        let mut px = x as i64;
        let mut py = y as i64;
        let mut d = 0i64;
        let mut found = false;
        while d < max_dist {
            px += dx;
            py += dy;
            d += 1;
            if px < 0 || py < 0 || px >= w as i64 || py >= h as i64 {
                break;
            }
            let idx = py as usize * w + px as usize;
            if !binary[idx] {
                let o = idx * 3;
                let wgt = 1.0 / (d as f64 * d as f64);
                acc[0] += frame[o] as f64 * wgt;
                acc[1] += frame[o + 1] as f64 * wgt;
                acc[2] += frame[o + 2] as f64 * wgt;
                wsum += wgt;
                nearest = nearest.min(d);
                found = true;
                break;
            }
        }
        let _ = found;
    }
    if wsum > 0.0 {
        (
            [
                (acc[0] / wsum).round().clamp(0.0, 255.0) as u8,
                (acc[1] / wsum).round().clamp(0.0, 255.0) as u8,
                (acc[2] / wsum).round().clamp(0.0, 255.0) as u8,
            ],
            nearest,
        )
    } else {
        // Entire neighbourhood masked: the sequence restorer may have a
        // previous-frame estimate. Returning zero here lets its caller choose
        // that estimate without copying the artifact itself. -1 marks "no ray
        // reached the outside", i.e. deep interior.
        ([0, 0, 0], -1)
    }
}

/// How much of the previous level an exponential filter keeps.
///
/// Lag is `rate * w / (1 - w)`, so `W_STABLE` stays small: at the ~1 level per
/// frame drift measured on real footage it lags by well under one level, while
/// still damping per-frame jitter. Anything much larger trades flicker for a
/// permanent brightness offset between the patch and its surroundings.
const W_STABLE: f64 = 0.35;
const W_MOVING: f64 = 0.05;
/// Ring delta (mean absolute RGB change) mapped onto those two weights.
const RING_D_LO: f64 = 1.0;
const RING_D_HI: f64 = 8.0;
/// Smoothed level vs. measured level disagreement that means "the scene
/// changed" (cut, flash, mask jump): adopt the measurement outright instead of
/// easing into it over several frames behind the moving scene.
const DC_SNAP_ESCAPE: f64 = 12.0;
/// A jump at least this big to the next frame means a cut is coming, so the
/// current level must not be carried across it.
const CUT_AHEAD_DELTA: f64 = 12.0;
/// Reusing a previous-frame observation needs the *local* neighbourhood - not
/// just the global ring - to have stayed put. Two frames that disagree
/// geometrically blend into a ghost.
const OBS_BLOCK: usize = 16;
const OBS_MAX_BLOCK_DELTA: f64 = 6.0;
const OBS_MIX: f64 = 0.5;

/// A per-level colour plane plus its coverage weight for the pyramid fill.
#[derive(Default)]
struct PyramidLevel {
    w: usize,
    h: usize,
    c: Vec<[f32; 3]>,
    wgt: Vec<f32>,
}

/// Deterministic, **state-free** region fill (a "push-pull" pyramid).
///
/// This exists because the user's hard requirement is "no flicker, ever", and
/// an estimator can only be driven towards zero flicker, never to it. The
/// temporal restorer has to *infer* what sits behind the logo; every inference
/// drifts, and a drifting offset reads as a box that pulses.
///
/// This filler infers nothing and remembers nothing. Every output pixel is a
/// weighted average of pixels that already exist in the current frame:
///
///   * downsample  — a coarse pixel is the weighted mean of its children;
///   * upsample    — a fine hole pixel takes the bilinear coarse value;
///   * composite   — `out = src * (1 - a) + fill * a`.
///
/// Every step is a convex combination (non-negative weights, sum = 1). For any
/// such combination `|avg(a) - avg(b)| <= max|a - b|`, so the frame-to-frame
/// change of the repair is bounded by the frame-to-frame change of the source.
/// **The repair provably cannot flicker more than the video already does.**
/// Camera motion, scene cuts and cuts inside the mask all pass straight through.
///
/// The trade is explicit and deliberate: the filled area comes out smooth
/// (gradients and lighting are preserved, fine texture is not). That is exactly
/// what "at least give me a blur" asks for, and it is the mode to reach for when
/// stability matters more than inventing detail.
pub(crate) struct StableBlurFiller {
    /// Bounding box of the work area, already clamped to the frame.
    x0: usize,
    y0: usize,
    bw: usize,
    bh: usize,
    /// Level 0 is `bw x bh`; each following level is halved.
    levels: Vec<PyramidLevel>,
    /// Mean colour of the unmasked pixels in the work area. Used only as a
    /// last-resort fallback when a coarse level has no coverage at all (a mask
    /// that fills the whole frame), so the result can never be garbage.
    fallback: [f32; 3],
    /// Distance from each work-area pixel to the nearest unmasked pixel
    /// (0 outside the mask). Scratch, recomputed per frame because a tracked
    /// mask moves.
    dist: Vec<f32>,
    seed: Vec<bool>,
    /// Depth over which the level correction reaches full strength. The
    /// correction is 0 exactly at the mask boundary, so no seam can open.
    ramp: f32,
}

/// Chamfer distance transform: distance from every pixel to the nearest pixel
/// where `seed` is true. Two raster passes, 8-connected (`1` / `sqrt(2)`).
/// Used to fade the level correction out at the mask boundary.
fn chamfer_distance(seed: &[bool], w: usize, h: usize) -> Vec<f32> {
    let inf = 1e20f32;
    let d1 = 1.0f32;
    let d2 = std::f32::consts::SQRT_2;
    let mut d = vec![inf; w * h];
    for (i, s) in seed.iter().enumerate() {
        if *s {
            d[i] = 0.0;
        }
    }
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            let mut v = d[i];
            if y > 0 {
                let u = i - w;
                v = v.min(d[u] + d1);
                if x > 0 {
                    v = v.min(d[u - 1] + d2);
                }
                if x + 1 < w {
                    v = v.min(d[u + 1] + d2);
                }
            }
            if x > 0 {
                v = v.min(d[i - 1] + d1);
            }
            d[i] = v;
        }
    }
    for y in (0..h).rev() {
        for x in (0..w).rev() {
            let i = y * w + x;
            let mut v = d[i];
            if y + 1 < h {
                let u = i + w;
                v = v.min(d[u] + d1);
                if x > 0 {
                    v = v.min(d[u - 1] + d2);
                }
                if x + 1 < w {
                    v = v.min(d[u + 1] + d2);
                }
            }
            if x + 1 < w {
                v = v.min(d[i + 1] + d1);
            }
            d[i] = v;
        }
    }
    d
}

impl StableBlurFiller {
    /// Build the pyramid geometry for a mask. The work area is the mask bounds
    /// padded by roughly its own size so the coarsest level still sees real
    /// background on every side; without that the hole would simply be filled
    /// with more hole.
    fn new(binary: &[bool], w: usize, h: usize) -> Self {
        let mut bx0 = usize::MAX;
        let mut by0 = usize::MAX;
        let mut bx1 = 0usize;
        let mut by1 = 0usize;
        for y in 0..h {
            for x in 0..w {
                if binary[y * w + x] {
                    if x < bx0 {
                        bx0 = x;
                    }
                    if x > bx1 {
                        bx1 = x;
                    }
                    if y < by0 {
                        by0 = y;
                    }
                    if y > by1 {
                        by1 = y;
                    }
                }
            }
        }
        if bx0 == usize::MAX {
            // Empty mask: still produce a valid (if trivial) plan.
            return Self {
                x0: 0,
                y0: 0,
                bw: 1,
                bh: 1,
                levels: Vec::new(),
                fallback: [0.0; 3],
                dist: Vec::new(),
                seed: Vec::new(),
                ramp: 3.0,
            };
        }
        let pad = (bx1 - bx0 + 1).max(by1 - by0 + 1).max(16);
        let x0 = bx0.saturating_sub(pad);
        let y0 = by0.saturating_sub(pad);
        let x1 = (bx1 + pad).min(w - 1);
        let y1 = (by1 + pad).min(h - 1);
        let bw = (x1 - x0 + 1).max(1);
        let bh = (y1 - y0 + 1).max(1);

        let mut levels: Vec<PyramidLevel> = Vec::new();
        let (mut lw, mut lh) = (bw, bh);
        loop {
            levels.push(PyramidLevel {
                w: lw,
                h: lh,
                ..Default::default()
            });
            if lw <= 2 && lh <= 2 {
                break;
            }
            lw = (lw / 2).max(1);
            lh = (lh / 2).max(1);
            // Safety valve: a pathological size cannot loop forever.
            if levels.len() > 24 {
                break;
            }
        }
        for l in levels.iter_mut() {
            let n = l.w * l.h;
            l.c = vec![[0.0; 3]; n];
            l.wgt = vec![0.0; n];
        }
        let ramp = (((bx1 - bx0 + 1).min(by1 - by0 + 1)) as f32 / 4.0).max(3.0);
        let n = bw * bh;
        Self {
            x0,
            y0,
            bw,
            bh,
            levels,
            fallback: [0.0; 3],
            dist: vec![0.0; n],
            seed: vec![false; n],
            ramp,
        }
    }

    fn bilinear(lc: &[[f32; 3]], lw: usize, lh: usize, gx: f32, gy: f32) -> [f32; 3] {
        let cx = gx.clamp(0.0, lw as f32 - 1.0);
        let cy = gy.clamp(0.0, lh as f32 - 1.0);
        let ix = cx as usize;
        let iy = cy as usize;
        let jx = (ix + 1).min(lw - 1);
        let jy = (iy + 1).min(lh - 1);
        let tx = cx - ix as f32;
        let ty = cy - iy as f32;
        let p00 = lc[iy * lw + ix];
        let p10 = lc[iy * lw + jx];
        let p01 = lc[jy * lw + ix];
        let p11 = lc[jy * lw + jx];
        let mut out = [0.0f32; 3];
        for k in 0..3 {
            let a = p00[k] + (p10[k] - p00[k]) * tx;
            let b = p01[k] + (p11[k] - p01[k]) * tx;
            out[k] = a + (b - a) * ty;
        }
        out
    }

    /// Fill `out` in place for one frame. Reads only `cur`; no state crosses
    /// the call boundary, so calling this on frames in any order gives the same
    /// answer for the same pixels.
    fn process_frame(
        &mut self,
        cur: &[u8],
        out: &mut [u8],
        alpha: &[u8],
        binary: &[bool],
        w: usize,
        h: usize,
        strength: f64,
    ) {
        if self.levels.is_empty() || self.bw < 1 || self.bh < 1 {
            return;
        }
        let s = strength.clamp(0.0, 1.0) as f32;
        let (bw, bh, x0, y0) = (self.bw, self.bh, self.x0, self.y0);

        // --- Level 0: copy the work area, weight 0 inside the hole ----------
        let mut sum = [0.0f64; 3];
        let mut cnt = 0.0f64;
        {
            let l0 = &mut self.levels[0];
            for y in 0..bh {
                let row = (y0 + y) * w + x0;
                for x in 0..bw {
                    let p = row + x;
                    let o = p * 3;
                    let i = y * bw + x;
                    l0.c[i] = [cur[o] as f32, cur[o + 1] as f32, cur[o + 2] as f32];
                    if binary[p] {
                        l0.wgt[i] = 0.0;
                    } else {
                        l0.wgt[i] = 1.0;
                        sum[0] += cur[o] as f64;
                        sum[1] += cur[o + 1] as f64;
                        sum[2] += cur[o + 2] as f64;
                        cnt += 1.0;
                    }
                }
            }
        }
        self.fallback = if cnt > 0.0 {
            [
                (sum[0] / cnt) as f32,
                (sum[1] / cnt) as f32,
                (sum[2] / cnt) as f32,
            ]
        } else {
            [0.0; 3]
        };

        // --- Downsample: a coarse pixel is the weighted mean of its children --
        for li in 1..self.levels.len() {
            let (pw, ph) = (self.levels[li - 1].w, self.levels[li - 1].h);
            let (cw, ch) = (self.levels[li].w, self.levels[li].h);
            for y in 0..ch {
                for x in 0..cw {
                    let mut acc = [0.0f32; 3];
                    let mut accw = 0.0f32;
                    let mut n = 0usize;
                    for dy in 0..2 {
                        for dx in 0..2 {
                            let px = (x * 2 + dx).min(pw - 1);
                            let py = (y * 2 + dy).min(ph - 1);
                            let pi = py * pw + px;
                            let wi = self.levels[li - 1].wgt[pi];
                            if wi > 0.0 {
                                let ci = self.levels[li - 1].c[pi];
                                acc[0] += ci[0] * wi;
                                acc[1] += ci[1] * wi;
                                acc[2] += ci[2] * wi;
                                accw += wi;
                            }
                            n += 1;
                        }
                    }
                    let i = y * cw + x;
                    if accw > 1e-6 {
                        let inv = 1.0 / accw;
                        self.levels[li].c[i] = [acc[0] * inv, acc[1] * inv, acc[2] * inv];
                        self.levels[li].wgt[i] = accw / n as f32;
                    } else {
                        // No coverage at all (mask covers everything). Use the
                        // work-area mean so the result stays defined.
                        self.levels[li].c[i] = self.fallback;
                        self.levels[li].wgt[i] = 1e-6;
                    }
                }
            }
        }

        // --- Upsample: coarse fills fine, fine keeps its own pixels ----------
        // Weight 1 means "this pixel is real", so the blend is the identity
        // outside the hole and a straight replacement inside it.
        for li in (1..self.levels.len()).rev() {
            let (fw, fh) = (self.levels[li - 1].w, self.levels[li - 1].h);
            let (cw, ch) = (self.levels[li].w, self.levels[li].h);
            let sx = cw as f32 / fw as f32;
            let sy = ch as f32 / fh as f32;
            for y in 0..fh {
                let gy = (y as f32 + 0.5) * sy - 0.5;
                for x in 0..fw {
                    let i = y * fw + x;
                    let t = self.levels[li - 1].wgt[i];
                    if t >= 1.0 {
                        continue;
                    }
                    let gx = (x as f32 + 0.5) * sx - 0.5;
                    let cu = Self::bilinear(&self.levels[li].c, cw, ch, gx, gy);
                    let cf = self.levels[li - 1].c[i];
                    self.levels[li - 1].c[i] = [
                        cf[0] * t + cu[0] * (1.0 - t),
                        cf[1] * t + cu[1] * (1.0 - t),
                        cf[2] * t + cu[2] * (1.0 - t),
                    ];
                }
            }
        }

        // --- Level correction ------------------------------------------------
        //
        // A pyramid has to average over roughly the size of the hole to reach
        // its centre, so on a non-uniform background the raw fill sits a few
        // levels off the immediately surrounding pixels — which is exactly the
        // "soft box" the metric calls `|halo|`. Pin the interior to the ring
        // level, fading the correction to 0 at the boundary so no seam opens.
        // Both terms come from the current frame only, so this costs nothing
        // in determinism.
        {
            for y in 0..bh {
                let row = (y0 + y) * w + x0;
                for x in 0..bw {
                    self.seed[y * bw + x] = !binary[row + x];
                }
            }
            self.dist = chamfer_distance(&self.seed, bw, bh);
            let ring = outer_ring_average(cur, binary, w, h);
            let mut fsum = [0.0f64; 3];
            let mut fcnt = 0.0f64;
            {
                let l0 = &self.levels[0];
                for y in 0..bh {
                    let row = (y0 + y) * w + x0;
                    for x in 0..bw {
                        if binary[row + x] {
                            let c = l0.c[y * bw + x];
                            fsum[0] += c[0] as f64;
                            fsum[1] += c[1] as f64;
                            fsum[2] += c[2] as f64;
                            fcnt += 1.0;
                        }
                    }
                }
            }
            if fcnt > 0.0 {
                let delta = [
                    ring[0] as f64 - fsum[0] / fcnt,
                    ring[1] as f64 - fsum[1] / fcnt,
                    ring[2] as f64 - fsum[2] / fcnt,
                ];
                let l0 = &mut self.levels[0];
                for y in 0..bh {
                    let row = (y0 + y) * w + x0;
                    for x in 0..bw {
                        if !binary[row + x] {
                            continue;
                        }
                        let i = y * bw + x;
                        let t = (self.dist[i] / self.ramp).clamp(0.0, 1.0);
                        for k in 0..3 {
                            l0.c[i][k] = (l0.c[i][k] as f64 + delta[k] * t as f64)
                                .clamp(0.0, 255.0) as f32;
                        }
                    }
                }
            }
        }

        // --- Composite ------------------------------------------------------
        let l0c = &self.levels[0].c;
        for y in 0..bh {
            let row = (y0 + y) * w + x0;
            for x in 0..bw {
                let p = row + x;
                let a = (alpha[p] as f32 / 255.0) * s;
                if a <= 0.0 {
                    continue;
                }
                let f = l0c[y * bw + x];
                let o = p * 3;
                for k in 0..3 {
                    let v = cur[o + k] as f32 * (1.0 - a) + f[k] * a;
                    out[o + k] = v.clamp(0.0, 255.0) as u8;
                }
            }
        }
    }
}

/// Bounded, sequence-level background restoration for logo/watermark jobs.
///
/// This is intentionally not an `InpaintingEngine`: it needs frame order and a
/// small amount of full-frame state. It does not blur, mirror, or clone one
/// edge.
///
/// Why propagation is continuous, not gated
/// ----------------------------------------
/// The previous version froze the reconstruction whenever the surrounding ring
/// looked stable (`ring_delta <= 3`) and only rebuilt after the ring moved past
/// the threshold. On a real clip that produced a staircase: the repair held one
/// level for 6-20 frames (frame-to-frame delta ~0.003) while the true
/// background drifted about one level per frame, then snapped by the whole
/// accumulated drift in a single step - measured at up to +6.5 luminance levels
/// in one frame while the background moved under 1. That staircase *is* the
/// "flashing light" symptom. So every frame contributes its own reconstruction
/// and the temporal term only controls how fast the level may move.
///
/// What is smoothed, and what is not
/// ---------------------------------
/// Only the DC (background level) is smoothed, and only lightly. Per-pixel
/// structure always comes from the current frame, so the repair follows real
/// background motion and can never ghost or smear: mixing pixels from two
/// frames at the same coordinate is precisely what produces ghosting. On top of
/// that, a pixel the mask has *just* moved onto was visible in the previous
/// frame, so that real observation is reused directly under a local block-delta
/// guard - the case that matters for a tracked, moving logo.
struct TemporalBackgroundRestorer {
    previous_source: Vec<u8>,
    previous_binary: Vec<bool>,
    previous_fill: Vec<[u8; 3]>,
    previous_valid: Vec<bool>,
    previous_ready: bool,
    /// Smoothed background level. This is the only state that carries across
    /// frames; everything else is recomputed from the current frame.
    smooth_dc: [f64; 3],
    /// Unsmoothed ring level of the previous frame, used to bring a
    /// previous-frame observation up to the current exposure.
    previous_ring: [f64; 3],
    /// Per-block mean absolute scene change since the previous frame.
    block_delta: Vec<f64>,
    block_w: usize,
    /// Two-pass scratch: the current frame's ray estimate, and how deep the
    /// pixel sits inside the mask. Needed because the level correction is
    /// `target - mean(estimates)`, which is only known after every masked
    /// pixel has been sampled once.
    est_buf: Vec<[u8; 3]>,
    depth_buf: Vec<u8>,
    /// Depth (px) at which the level correction reaches full strength. Scaled
    /// to the mask so a small logo is not over-corrected and a large one is
    /// not left with a floating centre.
    ramp: f64,
    bounds: Option<(usize, usize, usize, usize)>,
    observations: u64,
    reconstructions: u64,
    fallbacks: u64,
}

impl TemporalBackgroundRestorer {
    fn new(binary: &[bool], w: usize, h: usize) -> Self {
        let mut min_x = w;
        let mut min_y = h;
        let mut max_x = 0usize;
        let mut max_y = 0usize;
        let mut found = false;
        for y in 0..h {
            for x in 0..w {
                if binary[y * w + x] {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                    found = true;
                }
            }
        }
        let block_w = (w + OBS_BLOCK - 1) / OBS_BLOCK;
        let block_h = (h + OBS_BLOCK - 1) / OBS_BLOCK;
        let ramp = if found {
            let narrow = (max_x - min_x + 1).min(max_y - min_y + 1) as f64;
            (narrow / 4.0).max(3.0)
        } else {
            8.0
        };
        Self {
            previous_source: vec![0; w * h * 3],
            previous_binary: vec![false; w * h],
            previous_fill: vec![[0; 3]; w * h],
            previous_valid: vec![false; w * h],
            previous_ready: false,
            smooth_dc: [0.0; 3],
            previous_ring: [0.0; 3],
            block_delta: vec![f64::MAX; block_w * block_h],
            block_w,
            est_buf: vec![[0; 3]; w * h],
            depth_buf: vec![0; w * h],
            ramp,
            bounds: found.then_some((min_x, min_y, max_x, max_y)),
            observations: 0,
            reconstructions: 0,
            fallbacks: 0,
        }
    }

    /// Mean absolute RGB change in a bounded outer reference ring. The mask
    /// itself is excluded, so a logo's brightness cannot falsely make the
    /// scene look unstable.
    fn ring_delta(
        &self,
        a: &[u8],
        b: &[u8],
        binary: &[bool],
        w: usize,
        h: usize,
    ) -> f64 {
        let Some((x0, y0, x1, y1)) = self.bounds else {
            return f64::MAX;
        };
        let r = 48usize;
        let xa = x0.saturating_sub(r);
        let ya = y0.saturating_sub(r);
        let xb = (x1 + r + 1).min(w);
        let yb = (y1 + r + 1).min(h);
        let mut sum = 0u64;
        let mut n = 0u64;
        for y in ya..yb {
            for x in xa..xb {
                let p = y * w + x;
                if binary[p] {
                    continue;
                }
                let o = p * 3;
                sum += (a[o] as i64 - b[o] as i64).unsigned_abs();
                sum += (a[o + 1] as i64 - b[o + 1] as i64).unsigned_abs();
                sum += (a[o + 2] as i64 - b[o + 2] as i64).unsigned_abs();
                n += 3;
            }
        }
        if n == 0 { f64::MAX } else { sum as f64 / n as f64 }
    }

    /// Per-block scene change since the previous frame, excluding the mask.
    /// `f64::MAX` marks "unknown" (no previous frame, or no unmasked sample in
    /// that block), which blocks observation reuse rather than allowing it.
    fn update_block_delta(&mut self, cur: &[u8], binary: &[bool], w: usize, h: usize) {
        for cell in self.block_delta.iter_mut() {
            *cell = f64::MAX;
        }
        if !self.previous_ready {
            return;
        }
        let bw = self.block_w;
        let mut sums = vec![0u64; self.block_delta.len()];
        let mut counts = vec![0u64; self.block_delta.len()];
        for y in 0..h {
            let row = (y / OBS_BLOCK) * bw;
            let yw = y * w;
            for x in 0..w {
                let p = yw + x;
                if binary[p] {
                    continue;
                }
                let bi = row + x / OBS_BLOCK;
                let o = p * 3;
                sums[bi] += (cur[o] as i64 - self.previous_source[o] as i64).unsigned_abs() as u64;
                sums[bi] +=
                    (cur[o + 1] as i64 - self.previous_source[o + 1] as i64).unsigned_abs() as u64;
                sums[bi] +=
                    (cur[o + 2] as i64 - self.previous_source[o + 2] as i64).unsigned_abs() as u64;
                counts[bi] += 3;
            }
        }
        for (i, cell) in self.block_delta.iter_mut().enumerate() {
            if counts[i] > 0 {
                *cell = sums[i] as f64 / counts[i] as f64;
            }
        }
    }

    fn process_frame(
        &mut self,
        cur: &[u8],
        next: Option<&[u8]>,
        out: &mut [u8],
        alpha: &[u8],
        binary: &[bool],
        w: usize,
        h: usize,
        max_dist: i64,
        strength: f64,
    ) {
        let ring = outer_ring_average(cur, binary, w, h);
        let ring_dc = [ring[0] as f64, ring[1] as f64, ring[2] as f64];
        let prev_ring_delta = if self.previous_ready {
            self.ring_delta(&self.previous_source, cur, binary, w, h)
        } else {
            f64::MAX
        };
        let cut_ahead = next
            .map(|n| self.ring_delta(cur, n, binary, w, h) >= CUT_AHEAD_DELTA)
            .unwrap_or(false);

        // Continuous propagation: the weight only decides how fast the level
        // may move, never whether the current frame contributes at all.
        let keep = if !self.previous_ready {
            0.0
        } else if cut_ahead || prev_ring_delta >= RING_D_HI {
            W_MOVING
        } else if prev_ring_delta <= RING_D_LO {
            W_STABLE
        } else {
            let t = (prev_ring_delta - RING_D_LO) / (RING_D_HI - RING_D_LO);
            W_STABLE + (W_MOVING - W_STABLE) * t
        };

        let mut dc = ring_dc;
        if self.previous_ready {
            let gap = (ring_dc[0] - self.smooth_dc[0])
                .abs()
                .max((ring_dc[1] - self.smooth_dc[1]).abs())
                .max((ring_dc[2] - self.smooth_dc[2]).abs());
            if gap > DC_SNAP_ESCAPE {
                // Cut, flash, or mask jump: lagging behind it would leave a
                // wrong-level patch sitting on the new scene.
                dc = ring_dc;
            } else {
                for c in 0..3 {
                    dc[c] = self.smooth_dc[c] * keep + ring_dc[c] * (1.0 - keep);
                }
            }
        }
        self.smooth_dc = dc;
        let drift = if self.previous_ready {
            [
                ring_dc[0] - self.previous_ring[0],
                ring_dc[1] - self.previous_ring[1],
                ring_dc[2] - self.previous_ring[2],
            ]
        } else {
            [0.0; 3]
        };

        self.update_block_delta(cur, binary, w, h);
        let bw = self.block_w;

        // ---- Pass 1: sample the current frame and measure the estimate's DC.
        //
        // The 8-ray estimate samples a handful of boundary pixels, so its mean
        // drifts away from the true surrounding level — measured at 3.3 levels
        // off on average and swinging by up to 6.5 levels in one frame, which
        // is precisely the "visible box that flickers". Pinning the interior to
        // the surrounding level removes the offset; per-pixel structure is kept
        // because the correction is a uniform shift, not a replacement.
        let mut est_sum = [0f64; 3];
        let mut est_n = 0f64;
        for p in 0..(w * h) {
            if alpha[p] == 0 {
                self.previous_valid[p] = false;
                continue;
            }
            let x = p % w;
            let y = p / w;
            let (est, depth) = spatial_fill_pixel(cur, binary, w, h, x, y, max_dist);
            self.est_buf[p] = est;
            // -1 (no ray reached outside) means deep interior -> full strength.
            self.depth_buf[p] = if depth < 0 { u8::MAX } else { depth.min(255) as u8 };
            if binary[p] && est != [0, 0, 0] {
                est_sum[0] += est[0] as f64;
                est_sum[1] += est[1] as f64;
                est_sum[2] += est[2] as f64;
                est_n += 1.0;
            }
        }
        let est_mean = if est_n > 0.0 {
            [est_sum[0] / est_n, est_sum[1] / est_n, est_sum[2] / est_n]
        } else {
            ring_dc
        };
        let delta = [
            dc[0] - est_mean[0],
            dc[1] - est_mean[1],
            dc[2] - est_mean[2],
        ];

        // ---- Pass 2: composite, fading the correction out at the boundary.
        for p in 0..(w * h) {
            let av = alpha[p] as f64 / 255.0 * strength;
            if av <= 0.0 {
                continue;
            }
            let x = p % w;
            let y = p / w;
            let est = self.est_buf[p];
            let depth = self.depth_buf[p];
            // 0 at the mask edge (the ray estimate already matches its
            // neighbour there), 1 deep inside (pin to the surrounding level).
            let t = if depth == u8::MAX {
                1.0
            } else {
                (depth as f64 / self.ramp).clamp(0.0, 1.0)
            };
            let mut fill = if est == [0, 0, 0] {
                // No outer ray found a sample. Never fall back to the original
                // masked pixel: that is the exact failure mode that leaves a
                // logo/text ghost visible.
                self.fallbacks += 1;
                if self.previous_valid[p] {
                    let f = self.previous_fill[p];
                    [f[0] as f64, f[1] as f64, f[2] as f64]
                } else {
                    dc
                }
            } else {
                self.reconstructions += 1;
                [
                    est[0] as f64 + delta[0] * t,
                    est[1] as f64 + delta[1] * t,
                    est[2] as f64 + delta[2] * t,
                ]
            };

            // The mask just moved onto this pixel, so the previous frame saw
            // the real background here. Reuse it under a local stability
            // guard; `binary[p]` (not the feathered alpha) is required so the
            // rim can never pull the artifact back in.
            if self.previous_ready && binary[p] && !self.previous_binary[p] {
                let bd = self.block_delta[(y / OBS_BLOCK) * bw + x / OBS_BLOCK];
                if bd <= OBS_MAX_BLOCK_DELTA {
                    self.observations += 1;
                    let o = p * 3;
                    for c in 0..3 {
                        let observed = self.previous_source[o + c] as f64 + drift[c];
                        fill[c] = fill[c] * (1.0 - OBS_MIX) + observed * OBS_MIX;
                    }
                }
            }

            let o = p * 3;
            for c in 0..3 {
                out[o + c] = (cur[o + c] as f64 * (1.0 - av) + fill[c] * av)
                    .round()
                    .clamp(0.0, 255.0) as u8;
            }
            // Store the reconstruction itself, never the composited pixel: at
            // the feather rim - and whenever strength < 1 - the composited
            // value is still partly the artifact, and carrying it forward
            // would reintroduce it.
            self.previous_valid[p] = binary[p];
            if self.previous_valid[p] {
                self.previous_fill[p] = [
                    fill[0].round().clamp(0.0, 255.0) as u8,
                    fill[1].round().clamp(0.0, 255.0) as u8,
                    fill[2].round().clamp(0.0, 255.0) as u8,
                ];
            }
        }

        self.previous_source.copy_from_slice(cur);
        self.previous_binary.copy_from_slice(binary);
        self.previous_ring = ring_dc;
        self.previous_ready = true;
    }
}

/// Render the inpainted sidecar video for the full source clip.
/// Removes the partially-written output unless disarmed.
///
/// `render_inpaint` has several failure exits — user cancel, a decoder read
/// error, the encoder dying, a short write — and only ONE of them used to
/// clean up. A cancelled render therefore left a partial `.tmp.mp4` in the
/// derived cache (hundreds of MB of garbage the user cannot see or reclaim).
/// An RAII guard covers every path, including ones added later.
struct RemoveOnDrop<'a> {
    path: &'a Path,
    armed: bool,
}

impl Drop for RemoveOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(self.path);
        }
    }
}

/// RAII cleanup for the raw RGB spool used by the full render. Spooling is
/// deliberately bounded to the output file's directory and avoids a second
/// Windows named pipe for the encoder, which is what caused full renders to
/// fail after the one-frame preview succeeded.
struct RemoveTempPath {
    path: PathBuf,
}

impl Drop for RemoveTempPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Render the removal sidecar.
///
/// `progress(percent, phase, detail)`: `phase` is the machine-readable stage
/// ("tracking" | "inpainting"); `detail` is the human line for the progress
/// bar ("Frame 142 / 840", or why an engine was degraded).
/// Decide whether this job runs the AI path, and why not if it does not.
///
/// Returns `Some(inpainter)` only when the *requested* engine is genuinely
/// runnable. Anything else — no weights, no runtime, unsupported CPU — returns
/// `None` plus a user-facing reason, and the caller falls back to the existing
/// reconstruction. This is what makes "report *AI model not installed*, never
/// download anything" true: the check is cheap, explicit and offline.
fn ai_inpainter_for(job: &MagicJob) -> (Option<yx_inpaint::Inpainter>, Option<String>) {
    if matches!(
        job.restoration_strategy,
        MagicRestorationStrategy::Existing
            | MagicRestorationStrategy::Temporal
            | MagicRestorationStrategy::Blur
    ) {
        return (None, None);
    }
    let requested = job.engine_id();
    if requested == yx_inpaint::EngineId::BuiltInCpu {
        return (None, None);
    }
    let settings = yx_inpaint::AiSettings::probe();
    let (p, notice) = yx_inpaint::Inpainter::new(requested, settings);
    if p.availability().is_ready() && p.engine_id() == requested {
        return (Some(p), None);
    }
    // `Inpainter::new` already substituted the built-in engine; we go one step
    // further and use the *existing* temporal reconstruction, which is the
    // documented fallback and is what these users already have.
    let msg = notice.or_else(|| {
        p.availability()
            .message()
            .map(|m| format!("{m} Using the built-in remover instead."))
    });
    (None, msg)
}

/// Build the offset-0 feathered alpha mask (255 = remove) and the dilated
/// boolean coverage. Shared by the full render and the single-frame preview so
/// both reconstruct exactly the same pixels for the same brush.
/* ------------------------------------------------------------------ */
/* Recolor — stateless region color transform (Magic Removal: Recolor)  */
/* ------------------------------------------------------------------ */

/// Reference Lab distance at which `tolerance == 1.0`. The Lab space diagonal
/// is roughly sqrt(100^2 + 128^2 + 128^2) ≈ 200, so at tolerance 1.0 a pixel
/// may sit anywhere in a very broad neighborhood of `from` and still be fully
/// transformed. This keeps `tolerance` a friendly 0..1 slider.
const LAB_REACH: f64 = 200.0;

/// sRGB (0..255) → linear.
fn srgb_to_linear(c: f64) -> f64 {
    let c = c / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Linear → sRGB (0..255), clamped.
fn linear_to_srgb(c: f64) -> f64 {
    let c = if c <= 0.0031308 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (c * 255.0).clamp(0.0, 255.0)
}

/// sRGB → CIE Lab (D65). Lab is perceptually uniform, so lerping in it keeps
/// "deep blue → light blue" looking like a lightness lift instead of one
/// channel blowing out.
fn rgb_to_lab(r: u8, g: u8, b: u8) -> [f64; 3] {
    let r = srgb_to_linear(r as f64);
    let g = srgb_to_linear(g as f64);
    let b = srgb_to_linear(b as f64);
    // sRGB → XYZ (D65).
    let x = r * 0.4124564 + g * 0.3575761 + b * 0.1804375;
    let y = r * 0.2126729 + g * 0.7151522 + b * 0.0721750;
    let z = r * 0.0193339 + g * 0.1191920 + b * 0.9503041;
    let xn = 0.95047;
    let yn = 1.0;
    let zn = 1.08883;
    let f = |t: f64| -> f64 {
        if t > 0.008856 {
            t.powf(1.0 / 3.0)
        } else {
            7.787 * t + 16.0 / 116.0
        }
    };
    let fx = f(x / xn);
    let fy = f(y / yn);
    let fz = f(z / zn);
    [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
}

/// CIE Lab (D65) → sRGB (0..255).
fn lab_to_rgb(lab: [f64; 3]) -> [u8; 3] {
    let l = lab[0];
    let a = lab[1];
    let bb = lab[2];
    let fy = (l + 16.0) / 116.0;
    let fx = fy + a / 500.0;
    let fz = fy - bb / 200.0;
    let finv = |t: f64| -> f64 {
        let t3 = t * t * t;
        if t3 > 0.008856 {
            t3
        } else {
            (t - 16.0 / 116.0) / 7.787
        }
    };
    let xn = 0.95047;
    let yn = 1.0;
    let zn = 1.08883;
    let x = finv(fx) * xn;
    let y = finv(fy) * yn;
    let z = finv(fz) * zn;
    let r = x * 3.2404542 + y * -1.5371385 + z * -0.4985314;
    let g = x * -0.9692660 + y * 1.8760108 + z * 0.0415560;
    let b = x * 0.0556434 + y * -0.2040259 + z * 1.0572252;
    [
        linear_to_srgb(r) as u8,
        linear_to_srgb(g) as u8,
        linear_to_srgb(b) as u8,
    ]
}

/// Euclidean distance in Lab (perceptual color distance).
fn lab_dist(a: [f64; 3], b: [f64; 3]) -> f64 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

/// Apply a [`MagicColorOp`] to `cur`, writing the result into `out`.
///
/// Pure function of `(pixel, alpha, op)`: no frame-to-frame state, so calling
/// it on frame N then frame M gives the same pixels for the same inputs — the
/// operation cannot flicker. For each masked pixel (alpha > 0):
///   1. membership `m` ∈ [0,1]: 1 when `from` is unset, else a soft falloff
///      from 1 (pixel equals `from`) to 0 (pixel is `tolerance` away in Lab).
///   2. blend `t = alpha/255 * m * strength`.
///   3. output Lab = lerp(current Lab, target Lab, t); convert back to sRGB.
/// Pixels outside the mask are left exactly as `cur` (out starts as a clone of
/// cur in the callers), so the mask edge is the only place anything moves.
pub fn apply_color_op(
    op: &MagicColorOp,
    cur: &[u8],
    out: &mut [u8],
    alpha: &[u8],
    w: usize,
    h: usize,
) {
    let strength = op.strength.clamp(0.0, 1.0);
    let tolerance = (op.tolerance.clamp(0.0, 1.0) * LAB_REACH).max(1e-3);
    let to_lab = rgb_to_lab(op.to[0], op.to[1], op.to[2]);
    let from_lab = op.from.map(|c| rgb_to_lab(c[0], c[1], c[2]));
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let p = row + x;
            let a = alpha[p] as f64 / 255.0;
            if a <= 0.0 {
                continue;
            }
            let o = p * 3;
            let cur_lab = rgb_to_lab(cur[o], cur[o + 1], cur[o + 2]);
            let m = match from_lab {
                Some(fl) => 1.0 - (lab_dist(cur_lab, fl) / tolerance).clamp(0.0, 1.0),
                None => 1.0,
            };
            let t = a * m * strength;
            if t <= 0.0 {
                continue;
            }
            let nb = [
                cur_lab[0] + (to_lab[0] - cur_lab[0]) * t,
                cur_lab[1] + (to_lab[1] - cur_lab[1]) * t,
                cur_lab[2] + (to_lab[2] - cur_lab[2]) * t,
            ];
            let rgb = lab_to_rgb(nb);
            out[o] = rgb[0];
            out[o + 1] = rgb[1];
            out[o + 2] = rgb[2];
        }
    }
}

fn build_alpha(job: &MagicJob, w: usize, h: usize) -> Result<(Vec<u8>, Vec<bool>), String> {
    let binary0 = rasterize_mask(&job.strokes, w, h, 0.0, 0.0);
    let expand_px = (job.expand * h as f64).round() as usize;
    let feather_px = (job.feather * h as f64).round() as usize;
    let dilated = dilate_bool(&binary0, w, h, expand_px);
    let mut alpha: Vec<u8> = dilated
        .iter()
        .map(|v| if *v { 255u8 } else { 0u8 })
        .collect();
    if feather_px > 0 {
        let blurred = blur_u8(&alpha, w, h, feather_px);
        // The core of the mask MUST remain 255 (100% removal); the blurred
        // fringe extends outward for a smooth boundary.
        for i in 0..alpha.len() {
            alpha[i] = if dilated[i] { 255 } else { blurred[i] };
        }
    }
    if !dilated.iter().any(|v| *v) {
        return Err("no mask coverage — brush over the element to remove".into());
    }
    Ok((alpha, dilated))
}


/// Decode the anchor frame, reconstruct the masked region through the selected
/// engine, and write it as a PNG the UI can display. This is the **Preview**
/// before a full run: it is one frame, ROI-only, and never touches the source.
///
/// Engine choice mirrors [`render_inpaint`]: the requested engine if it can run,
/// otherwise the built-in reconstructor — so the preview matches what Remove
/// will actually produce for that frame.
pub fn render_preview(job: &MagicJob, out: &Path) -> Result<(), String> {
    let info = probe_media(&job.source).map_err(|e| e.to_string())?;
    if !info.has_video || info.width < 8 || info.height < 8 {
        return Err("source has no video track".into());
    }
    let w = info.width as usize;
    let h = info.height as usize;

    let (alpha0, dilated) = build_alpha(job, w, h)?;

    let settings = yx_inpaint::AiSettings::probe();
    let mut engine_id = job.engine_id();
    // The requested engine may be unavailable (e.g. LaMa not installed) — for a
    // preview we still want *a* result, so fall back to the built-in one rather
    // than producing nothing.
    if !yx_inpaint::engine_for_with(engine_id, &settings)
        .availability()
        .is_ready()
    {
        engine_id = yx_inpaint::EngineId::BuiltInCpu;
    }
    let (mut inpainter, notice) = yx_inpaint::Inpainter::new(engine_id, settings);
    if let Some(n) = notice {
        tracing::warn!("magic preview degraded: {n}");
    }
    inpainter.set_strength(job.strength.clamp(0.0, 1.0));

    // One frame at the anchor. The reader decodes from the seek point; we take
    // the first frame and drop the reader — no buffering of the whole clip.
    let mut reader =
        FrameReader::spawn(&job.source, &["-ss", &format!("{:.3}", job.anchor_time)], "rgb24", None)?;
    reader.frame_bytes = w * h * 3;
    let mut frame: Vec<u8> = Vec::with_capacity(w * h * 3);
    if !reader.next_frame(&mut frame)? || frame.len() < w * h * 3 {
        return Err("could not decode the preview frame".into());
    }
    // The reader owns a live ffmpeg child holding two OS pipes; kill it before
    // `write_png` spawns the encoder. On Windows the lingering pipes made the
    // encoder spawn fail with `ERROR_ALL_PIPE_INSTANCES_BUSY` (os error 231).
    drop(reader);

    // The preview must show what Remove will actually produce. Both built-in
    // strategies bypass the neural engine so a single-frame preview can never
    // disagree with the full run.
    if let Some(op) = job.color_op.as_ref() {
        // A Recolor job is not a removal: apply the stateless color transform
        // in place. No engine, no temporal state — what you brush is what you
        // recolor, so the preview is the exact result the full run produces.
        // A separate buffer is needed because `apply_color_op` reads `cur`
        // while it writes `out` (a frame cannot be borrowed both ways at once).
        let mut recolored = frame.clone();
        apply_color_op(op, &frame, &mut recolored, &alpha0, w, h);
        frame = recolored;
    } else if job.restoration_strategy == MagicRestorationStrategy::Blur {
        let source = frame.clone();
        let mut filler = StableBlurFiller::new(&dilated, w, h);
        filler.process_frame(
            &source,
            &mut frame,
            &alpha0,
            &dilated,
            w,
            h,
            job.strength.clamp(0.0, 1.0),
        );
    } else if job.restoration_strategy == MagicRestorationStrategy::Temporal {
        // A temporal preview has no future window, so run the same first-frame
        // outer-ring strategy used by the full render instead of showing a
        // misleading LaMa-only preview.
        let source = frame.clone();
        let mut restorer = TemporalBackgroundRestorer::new(&dilated, w, h);
        restorer.process_frame(
            &source,
            None,
            &mut frame,
            &alpha0,
            &dilated,
            w,
            h,
            (w.max(h) as i64).max(64),
            job.strength.clamp(0.0, 1.0),
        );
    } else {
        // Reconstruct the masked region in place (ROI only, source resolution kept).
        inpainter
            .process_frame(&mut frame, &alpha0, w as u32, h as u32)
            .map_err(|e| format!("preview inpaint failed: {e}"))?;
    }

    write_png(&frame, w, h, out)
}

/// Encode raw RGB24 to a PNG via ffmpeg (no extra image crate dependency).
///
/// The RGB blob is handed over as a temp file next to the output instead of
/// piped stdin. Every `Stdio::piped()` burns a Windows named-pipe instance
/// for the lifetime of the child, and once the process-wide budget is gone
/// later `CreateProcess` calls fail with `ERROR_PIPE_BUSY` ("All pipe
/// instances are busy") — the same failure class that already forced the
/// decoder to `Stdio::null()` stdin (see `FrameReader::spawn`, where the
/// symptom surfaced to users as Magic Remove refusing to run a second clip).
/// A one-frame encode has no streaming requirement, so a file is strictly
/// more robust. `-y` because previews are routinely re-rendered in place.
fn write_png(rgb: &[u8], w: usize, h: usize, out: &Path) -> Result<(), String> {
    let out_str = out.to_str().ok_or_else(|| "preview path is not valid UTF-8".to_string())?;
    let tmp = out.with_extension("raw.tmp");
    let tmp_str = tmp
        .to_str()
        .ok_or_else(|| "temp path is not valid UTF-8".to_string())?;
    std::fs::write(&tmp, rgb).map_err(|e| format!("raw temp write failed: {e}"))?;
    let mut enc = command_ffmpeg();
    enc.args([
        "-v",
        "error",
        "-nostdin",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgb24",
        "-s",
        &format!("{w}x{h}"),
        "-i",
        tmp_str,
        "-frames:v",
        "1",
        "-y",
        out_str,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    let mut child = crate::KillOnDrop(
        enc.spawn()
            .map_err(|e| format!("png encode spawn failed: {e}"))?,
    );
    let status = child
        .wait()
        .map_err(|e| format!("png encode wait failed: {e}"))?;
    let _ = std::fs::remove_file(&tmp);
    if !status.success() {
        return Err("png encode failed".into());
    }
    Ok(())
}

pub fn render_inpaint(
    job: &MagicJob,
    out: &Path,
    cancel: Option<&AtomicBool>,
    progress: &dyn Fn(f64, &str, &str),
) -> Result<(), String> {
    let mut cleanup = RemoveOnDrop {
        path: out,
        armed: true,
    };
    let info = probe_media(&job.source).map_err(|e| e.to_string())?;
    if !info.has_video || info.width < 8 || info.height < 8 {
        return Err("source has no video track".into());
    }
    let w = info.width as usize;
    let h = info.height as usize;
    let fps = if info.frame_rate > 0.1 {
        info.frame_rate
    } else {
        30.0
    };
    // Clip-scoped render: decode only the job's window; the sidecar's t=0 is
    // the window start (frontend/export remap clip in/out by `scope_in`).
    let (win_start_t, win_end_t) = job.window(info.duration.max(0.1));
    let win_dur = (win_end_t - win_start_t).max(0.1);
    let total_frames = ((win_dur * fps).ceil() as usize).max(1);

    // Precompute the feathered alpha mask (offset 0) once; per-frame masks are
    // integer shifts of it (box blur is shift-invariant away from the border).
    let (alpha0, binary_for_fill) = build_alpha(job, w, h)?;

    // --- Strategy selection -------------------------------------------------
    //
    // --- Engine selection -------------------------------------------------
    //
    // Both paths share everything above (decode, mask, encode). The only
    // difference is how the masked pixels are reconstructed:
    //   * AI     — ROI-only neural inpainting through `yx_inpaint`;
    //   * legacy — the existing temporal/spatial reconstruction.
    let recolor = job.color_op.is_some();
    let (mut inpainter, ai_notice) = if recolor {
        // Recolor needs no reconstruction engine — it is a stateless per-frame
        // color transform. Skip the engine probe entirely.
        (None, None)
    } else {
        ai_inpainter_for(job)
    };
    let ai = inpainter.is_some();
    let temporal = !recolor && job.restoration_strategy == MagicRestorationStrategy::Temporal;
    let blur = !recolor && job.restoration_strategy == MagicRestorationStrategy::Blur;

    // Temporal background memory: latest color seen while unmasked.
    // Legacy path only — the AI path never keeps a full-frame history, and at
    // 4K this pair is ~90 MB we simply do not allocate.
    let mut bg: Vec<[u8; 3]> = Vec::new();
    let mut bg_age: Vec<u32> = Vec::new();
    let max_age = (fps * 1.2).round().max(8.0) as u32;
    if !ai && !temporal && !blur && !recolor {
        bg = vec![[0u8; 3]; w * h];
        bg_age = vec![u32::MAX; w * h];
    }
    let mut temporal_restorer = temporal
        .then(|| TemporalBackgroundRestorer::new(&binary_for_fill, w, h));
    let mut blur_filler = blur.then(|| StableBlurFiller::new(&binary_for_fill, w, h));

    // Small lookahead buffer so early frames can sample just-ahead unmasked
    // pixels (object edges leave the mask quickly). The AI engine is a
    // single-image model — it never looks at the future, so it keeps exactly
    // one frame in flight.
    let frame_bytes = w * h * 3;
    let lookahead = if ai || blur || recolor {
        // The blur filler and recolor are state-free: neither looks at the
        // future.
        1
    } else if temporal {
        // The temporal strategy needs exactly one future candidate. Keeping
        // this at two frames bounds memory and avoids a second decoder pass.
        2
    } else {
        ((50 * 1024 * 1024) / frame_bytes.max(1)).clamp(2, 12) as usize
    };

    let scoped = job.is_scoped();
    let mut input_opts: Vec<String> = Vec::new();
    if scoped {
        // A hair of padding on the tail so the last frame always decodes.
        input_opts.push("-ss".into());
        input_opts.push(format!("{win_start_t:.3}"));
        input_opts.push("-t".into());
        input_opts.push(format!("{:.3}", win_dur + 0.05));
    }
    let input_refs: Vec<&str> = input_opts.iter().map(|s| s.as_str()).collect();

    // Use a raw RGB spool file for the full render. The previous decoder-pipe
    // plus encoder-pipe arrangement could exhaust Windows named-pipe instances
    // and fail before frame 1 was processed (`ERROR_PIPE_BUSY`). A file-backed
    // raw stream keeps the work bounded by the sidecar duration, uses no extra
    // stdin pipe, and still processes one frame at a time.
    let raw_path = out.with_extension("raw.tmp");
    let _raw_cleanup = RemoveTempPath {
        path: raw_path.clone(),
    };
    let mut raw_out = std::fs::File::create(&raw_path)
        .map_err(|e| format!("raw render spool create failed: {e}"))?;
    let mut reader = FrameReader::spawn(&job.source, &input_refs, "rgb24", None)?;
    reader.frame_bytes = frame_bytes;
    let _frame: Vec<u8> = Vec::with_capacity(frame_bytes);
    let mut lookahead_buf: std::collections::VecDeque<Vec<u8>> = std::collections::VecDeque::new();
    let mut filled_lookahead = 0usize;
    // Prime the lookahead with the first frames.
    while filled_lookahead < lookahead {
        let mut b = Vec::with_capacity(frame_bytes);
        if !reader.next_frame(&mut b)? {
            break;
        }
        lookahead_buf.push_back(b);
        filled_lookahead += 1;
    }

    let strength = job.strength.clamp(0.0, 1.0);
    let max_dist = (w.max(h) as i64).max(64);
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 8);
    // Row-aligned band size so every worker owns whole pixel rows.
    let total_px = w * h;
    let band = ((total_px + threads - 1) / threads).div_ceil(w) * w;
    // Reused across frames: allocating the shifted alpha + binary masks per
    // frame churned ~16 MB per frame at 4K (alpha u8 + bit-packed bool), which
    // is pure allocator/page-fault overhead on the hot path.
    let mut shifted: Vec<u8> = vec![0u8; total_px];
    let mut shifted_binary: Vec<bool> = vec![false; total_px];
    let mut fi: usize = 0;
    let write_err = |e: std::io::Error| format!("raw render spool write failed: {e}");
    // A degraded engine is announced once, up front: the user has to be able
    // to see *why* the AI path did not run, without reading a log file.
    let notice_txt = ai_notice.clone().unwrap_or_default();
    let frame_label =
        |n: usize| -> String { format!("Frame {} / {}", n.min(total_frames), total_frames) };
    // AI frames the engine could not reconstruct. They keep their original
    // pixels, so they must be counted and reported, never swallowed.
    let mut ai_failures: usize = 0;
    let mut ai_last_error: Option<String> = None;
    progress(0.0, "inpainting", &notice_txt);

    while let Some(cur) = lookahead_buf.pop_front() {
        if cancelled(cancel) {
            return Err("cancelled".into());
        }
        // Keep the lookahead window full.
        if filled_lookahead >= lookahead {
            filled_lookahead -= 1;
        }
        let mut nxt = Vec::with_capacity(frame_bytes);
        let has_next = reader.next_frame(&mut nxt)?;
        if has_next {
            lookahead_buf.push_back(nxt);
            filled_lookahead += 1;
        }

        // Frame index is sidecar-relative; keyframes are source-absolute.
        let (fdx, fdy) = offset_at(&job.keyframes, win_start_t + fi as f64 / fps);
        let sx = (fdx * w as f64).round() as i64;
        let sy = (fdy * h as f64).round() as i64;
        // Shift into the reused buffers; only the zero-offset case can borrow
        // the precomputed mask directly. The binary plane is only consumed by
        // the legacy spatial fallback, so the AI path never builds it.
        let alpha: &[u8] = if sx == 0 && sy == 0 {
            &alpha0
        } else {
            shift_plane_into(&alpha0, &mut shifted, w, h, sx, sy);
            &shifted
        };

        let mut out_frame = cur.clone();
        // Keep alpha and binary coverage in the same translated coordinate
        // system. This matters for tracked logos: the temporal strategy must
        // compare and sample the current mask position, not the anchor mask.
        let binary_ref_for_frame: &[bool] = if sx == 0 && sy == 0 {
            &binary_for_fill
        } else {
            shift_plane_bool_into(&binary_for_fill, &mut shifted_binary, w, h, sx, sy);
            &shifted_binary
        };
        // After refilling the queue, its front is the next decoded frame. The
        // temporal strategy uses it only as a candidate; it never copies it
        // wholesale into the current frame.
        let next_frame = if temporal {
            lookahead_buf.front().map(|b| b.as_slice())
        } else {
            None
        };
        if let Some(op) = job.color_op.as_ref() {
            // ---- Recolor path: stateless per-frame color transform ----------
            // `out_frame` starts as a clone of `cur`, so pixels outside the mask
            // are left untouched. The transform reads only `cur`, so it carries
            // no state and cannot flicker (a different input always yields a
            // different output by the same mapping — there is nothing to drift).
            apply_color_op(op, &cur, &mut out_frame, alpha, w, h);
        } else if let Some(ip) = inpainter.as_mut() {
            // ---- AI path: ROI extraction -> inference -> composite ----------
            //
            // Only the padded region around the mask is ever handed to the
            // engine; a 4K frame never goes through the model. The frame is
            // modified in place and the source resolution is preserved.
            ip.set_strength(strength);
            if let Err(e) = ip.process_frame(&mut out_frame, alpha, w as u32, h as u32) {
                ai_failures += 1;
                ai_last_error = Some(e.to_string());
                tracing::warn!("AI inpainting failed on frame {fi}: {e}");
                if ai_failures >= 3 && ip.stats.inferred == 0 {
                    // The engine cannot run on this material at all — stop now
                    // rather than encoding the whole clip untouched.
                    return Err(format!(
                        "AI removal failed ({e}). Switch the engine to Built-in and run again."
                    ));
                }
            }
        } else if let Some(filler) = blur_filler.as_mut() {
            // ---- Blur path: pure per-frame pyramid fill ---------------------
            // No state, no lookahead, no estimate. Cannot flicker by
            // construction (see `StableBlurFiller`).
            filler.process_frame(
                &cur,
                &mut out_frame,
                alpha,
                binary_ref_for_frame,
                w,
                h,
                strength,
            );
        } else if let Some(restorer) = temporal_restorer.as_mut() {
            restorer.process_frame(
                &cur,
                next_frame,
                &mut out_frame,
                alpha,
                binary_ref_for_frame,
                w,
                h,
                max_dist,
                strength,
            );
        } else {
            let binary_ref = binary_ref_for_frame;
            // Pass 1 (parallel bands): update temporal memory where unmasked.
            std::thread::scope(|s| {
                let mut rest_bg: &mut [[u8; 3]] = &mut bg;
                let mut rest_age: &mut [u32] = &mut bg_age;
                let mut done = 0usize;
                while done < total_px {
                    let take = band.min(total_px - done);
                    let (b, b_rest) = rest_bg.split_at_mut(take);
                    let (a, a_rest) = rest_age.split_at_mut(take);
                    rest_bg = b_rest;
                    rest_age = a_rest;
                    let base = done;
                    let cur = &*cur;
                    let alpha = alpha;
                    s.spawn(move || {
                        for (k, slot) in b.iter_mut().enumerate() {
                            let p = base + k;
                            if alpha[p] == 0 {
                                let o = p * 3;
                                *slot = [cur[o], cur[o + 1], cur[o + 2]];
                                a[k] = 0;
                            } else if a[k] != u32::MAX {
                                a[k] += 1;
                            }
                        }
                    });
                    done += take;
                }
            });
            // Pass 2 (parallel bands): fill masked pixels + composite.
            std::thread::scope(|s| {
                let mut rest_out: &mut [u8] = &mut out_frame;
                let mut done = 0usize;
                while done < total_px {
                    let take = band.min(total_px - done);
                    let (o_slice, o_rest) = rest_out.split_at_mut(take * 3);
                    rest_out = o_rest;
                    let base = done;
                    let cur = &*cur;
                    let alpha = alpha;
                    let binary = binary_ref;
                    let bg = &bg;
                    let bg_age = &bg_age;
                    s.spawn(move || {
                        for k in 0..take {
                            let p = base + k;
                            let av = alpha[p] as u32;
                            if av == 0 {
                                continue;
                            }
                            let o = p * 3;
                            let fill: [u8; 3] = if bg_age[p] <= max_age {
                                bg[p]
                            } else {
                                // No fresh temporal sample: pull color in from
                                // the mask boundary (small regions blend cleanly;
                                // large ones soften).
                                let mut est =
                                    spatial_fill_pixel(cur, binary, w, h, p % w, p / w, max_dist).0;
                                if est == [0, 0, 0] {
                                    // Never put the original masked pixel back
                                    // into the output: that is a visible logo/
                                    // text ghost. Use the current outer-ring
                                    // estimate when rays have no sample.
                                    est = outer_ring_average(cur, binary, w, h);
                                }
                                est
                            };
                            let af = (av as f64 / 255.0) * strength;
                            for c in 0..3 {
                                let orig = cur[o + c] as f64;
                                o_slice[k * 3 + c] = (orig * (1.0 - af) + fill[c] as f64 * af)
                                    .round()
                                    .clamp(0.0, 255.0)
                                    as u8;
                            }
                        }
                    });
                    done += take;
                }
            });
        } // end legacy (temporal) reconstruction path

        raw_out.write_all(&out_frame).map_err(write_err)?;
        fi += 1;
        // Frequent ticks: the UI must feel alive even on slow machines.
        if fi % 6 == 0 || fi >= total_frames {
            progress(
                (fi as f64 / total_frames as f64).min(1.0),
                "inpainting",
                &frame_label(fi),
            );
        }
        if fi >= total_frames + 4 {
            break;
        }
    }
    drop(raw_out);
    let mut enc = command_ffmpeg();
    enc.args([
        "-v",
        "error",
        "-nostdin",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgb24",
        "-s",
        &format!("{}x{}", info.width, info.height),
        "-r",
        &format!("{fps:.6}"),
        "-i",
        raw_path.to_str().ok_or("raw render spool path is not valid UTF-8")?,
        "-an",
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "18",
        "-pix_fmt",
        "yuv420p",
        "-movflags",
        "+faststart",
        "-y",
    ])
    .arg(out)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    let status = enc
        .status()
        .map_err(|e| format!("ffmpeg encode failed: {e}"))?;
    if !status.success() {
        return Err("ffmpeg encode failed".into());
    }
    // A job where the AI engine failed on a large share of frames is not a
    // result the user should quietly receive — most of the logo would still
    // be there.
    if ai_failures > 0 && ai_failures * 4 > fi {
        return Err(format!(
            "AI removal failed on {ai_failures} of {fi} frames ({}). \
             Switch the engine to Built-in and run again.",
            ai_last_error.unwrap_or_else(|| "unknown error".into())
        ));
    }
    // Success: the caller renames this file into the cache.
    cleanup.armed = false;
    let summary = match inpainter.as_ref() {
        Some(ip) => {
            let s = ip.stats;
            let mut d = format!(
                "{} · {} inferred, {} reused, {} empty",
                frame_label(fi),
                s.inferred,
                s.reused,
                s.skipped_empty
            );
            if ai_failures > 0 {
                d.push_str(&format!(" · {ai_failures} frame(s) kept the original"));
            }
            d
        }
        None if temporal => {
            let stats = temporal_restorer
                .as_ref()
                .map(|r| (r.reconstructions, r.observations, r.fallbacks))
                .unwrap_or_default();
            format!(
                "{} · temporal: {} reconstructed, {} observed from the previous frame, {} ring fallbacks",
                frame_label(fi), stats.0, stats.1, stats.2
            )
        }
        None => frame_label(fi),
    };
    progress(1.0, "inpainting", &summary);
    Ok(())
}

/// Convenience: run tracking then render, returning keyframes too.
pub fn track_and_render(
    job: &MagicJob,
    out: &Path,
    cancel: Option<Arc<AtomicBool>>,
    progress: &dyn Fn(f64, &str, &str),
) -> Result<Vec<MagicKeyframe>, String> {
    let kf = track_mask(job, cancel.as_deref(), &|p, phase| {
        progress(p * 0.35, phase, "")
    })?;
    let mut job2 = job.clone();
    job2.keyframes = kf.clone();
    render_inpaint(&job2, out, cancel.as_deref(), &|p, phase, detail| {
        progress(0.35 + p * 0.65, phase, detail)
    })?;
    Ok(kf)
}

/// Build the encoder side output path under `cache_dir` for a job.
pub fn cache_path(cache_dir: &Path, job: &MagicJob) -> PathBuf {
    let h = job.cache_hash(true);
    cache_dir.join(format!("magic_{h:016x}.mp4"))
}

/// Re-export nothing for now; errors are plain `String`s here.
pub type MagicError = String;

#[cfg(test)]
mod tests {
    use super::*;

    /// Diagnostic, not an assertion: measures whether the reconstruction is
    /// temporally stable on a REAL clip. Ignored by default so CI stays fast
    /// and hermetic; run it explicitly when investigating a flicker report:
    ///
    /// ```text
    /// FLICKER_CLIP="C:/path/clip.mp4" FLICKER_x="1136" FLICKER_y="576" \
    /// FLICKER_w="48" FLICKER_h="48" \
    ///   cargo test -p yx-media --features yx-inpaint/lama \
    ///   flicker_report -- --ignored --nocapture
    /// ```
    ///
    /// The quantity that settles "the patch blinks": the fill's step-to-step
    /// level change versus the level change of the content it replaces. A fill
    /// that merely follows the content is working; a fill that swings far more
    /// than the content is flickering.
    #[test]
    #[ignore = "needs FLICKER_CLIP and the LaMa model installed"]
    fn flicker_report() {
        let Ok(clip) = std::env::var("FLICKER_CLIP") else {
            return;
        };
        let num = |k: &str, d: usize| {
            std::env::var(k)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d)
        };
        let anchor: f64 = std::env::var("FLICKER_T0")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.0);
        let n = num("FLICKER_N", 30);
        let step: f64 = std::env::var("FLICKER_STEP")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1.0 / 25.0);
        let (mx, my) = (num("FLICKER_x", 1136), num("FLICKER_y", 576));
        let (mw, mh) = (num("FLICKER_w", 48), num("FLICKER_h", 48));

        let info = probe_media(Path::new(&clip)).expect("probe clip");
        let w = info.width as usize;
        let h = info.height as usize;

        let job = MagicJob {
            source: PathBuf::from(&clip),
            strokes: vec![MagicStroke {
                points: vec![],
                radius: 0.0,
                erase: false,
                rect: Some([
                    mx as f64 / w as f64,
                    my as f64 / h as f64,
                    mw as f64 / w as f64,
                    mh as f64 / h as f64,
                ]),
            }],
            keyframes: Vec::new(),
            anchor_time: anchor,
            expand: 0.010,
            feather: 0.008,
            accuracy: "medium".into(),
            strength: 1.0,
            scope_in: 0.0,
            scope_out: 0.0,
            engine: "lama".into(),
            restoration_strategy: MagicRestorationStrategy::Auto,
            color_op: None,
            removal_mode: None,
            lama_ready: false,
        };

        let settings = yx_inpaint::AiSettings::probe();
        let (mut inpainter, notice) = yx_inpaint::Inpainter::new(
            yx_inpaint::EngineId::Lama,
            settings.clone(),
        );
        println!("notice: {notice:?}");
        if !inpainter
            .engine_id()
            .eq(&yx_inpaint::EngineId::Lama)
        {
            println!("LaMa unavailable — skipping");
            return;
        }
        inpainter.set_strength(1.0);

        let (alpha, _) = build_alpha(&job, w, h).expect("mask");
        let mut prev_src: Option<f64> = None;
        let mut prev_out: Option<f64> = None;
        let (mut sds, mut ods) = (Vec::new(), Vec::new());
        let (mut ss, mut oo) = (Vec::new(), Vec::new());

        for i in 0..n {
            let t = anchor + i as f64 * step;
            let mut reader =
                FrameReader::spawn(Path::new(&clip), &["-ss", &format!("{t:.3}")], "rgb24", None)
                    .expect("reader");
            reader.frame_bytes = w * h * 3;
            let mut frame = Vec::with_capacity(w * h * 3);
            if !reader.next_frame(&mut frame).unwrap_or(false) || frame.len() < w * h * 3 {
                break;
            }
            drop(reader);

            let s = hole_mean(&frame, w, mx, my, mw, mh);
            inpainter
                .process_frame(&mut frame, &alpha, w as u32, h as u32)
                .expect("inpaint");
            let o = hole_mean(&frame, w, mx, my, mw, mh);

            if let (Some(ps), Some(po)) = (prev_src, prev_out) {
                sds.push((s - ps).abs());
                ods.push((o - po).abs());
            }
            ss.push(s);
            oo.push(o);
            prev_src = Some(s);
            prev_out = Some(o);
            println!("frame {i:>3} t={t:6.3} src {s:7.2} out {o:7.2}");
        }

        let avg = |v: &[f64]| {
            if v.is_empty() {
                0.0
            } else {
                v.iter().sum::<f64>() / v.len() as f64
            }
        };
        let swing = |v: &[f64]| {
            if v.is_empty() {
                0.0
            } else {
                let (mut lo, mut hi) = (f64::MAX, f64::MIN);
                for &x in v {
                    lo = lo.min(x);
                    hi = hi.max(x);
                }
                hi - lo
            }
        };

        println!("\n=== flicker report ({} frames) ===", ss.len());
        println!("source level: swing {:.2} mean step {:.3}", swing(&ss), avg(&sds));
        println!("fill   level: swing {:.2} mean step {:.3}", swing(&oo), avg(&ods));
        println!(
            "stats: frames {} inferred {} reused {}",
            inpainter.stats.frames, inpainter.stats.inferred, inpainter.stats.reused
        );
        let ratio = if avg(&sds) > 1e-9 {
            avg(&ods) / avg(&sds)
        } else {
            f64::NAN
        };
        println!("step ratio fill/source = {ratio:.2}");
        println!(
            "VERDICT: {}",
            if ratio > 2.0 {
                "FILL MOVES FAR MORE THAN THE CONTENT -> genuine flicker"
            } else if ratio > 1.2 {
                "fill moves somewhat more than the content -> mild instability"
            } else {
                "fill tracks the content -> no flicker"
            }
        );
    }

    /// Mean luminance inside a rectangle of an RGB24 frame.
    fn hole_mean(frame: &[u8], fw: usize, mx: usize, my: usize, mw: usize, mh: usize) -> f64 {
        let mut sum = 0.0f64;
        let mut n = 0usize;
        for y in my..my + mh {
            for x in mx..mx + mw {
                let o = (y * fw + x) * 3;
                sum += (frame[o] as f64 + frame[o + 1] as f64 + frame[o + 2] as f64) / 3.0;
                n += 1;
            }
        }
        if n == 0 {
            0.0
        } else {
            sum / n as f64
        }
    }

    #[test]
    fn rasterize_stamps_and_erases() {
        let stroke = MagicStroke {
            points: vec![[0.5, 0.5]],
            radius: 0.1,
            erase: false, rect: None,
        };
        let mask = rasterize_mask(&[stroke.clone()], 200, 100, 0.0, 0.0);
        // Center stamped, far corner untouched.
        assert!(mask[50 * 200 + 100]);
        assert!(!mask[0]);
        // Radius is a fraction of HEIGHT: ~10px vertical extent.
        assert!(mask[50 * 200 + 100 + 8]);
        assert!(!mask[50 * 200 + 100 + 15]);

        // Eraser strokes carve back out.
        let erase = MagicStroke {
            erase: true, rect: None,
            ..stroke.clone()
        };
        let mask2 = rasterize_mask(&[stroke.clone(), erase.clone()], 200, 100, 0.0, 0.0);
        assert!(!mask2[50 * 200 + 100]);

        // Translation shifts the mask (dx fraction of width).
        let shifted = rasterize_mask(&[stroke], 200, 100, 0.25, 0.0);
        assert!(shifted[50 * 200 + 150]);
        assert!(!shifted[50 * 200 + 100]);
    }

    #[test]
    fn polyline_stroke_is_contiguous() {
        let s = MagicStroke {
            points: vec![[0.1, 0.5], [0.9, 0.5]],
            radius: 0.05,
            erase: false, rect: None,
        };
        let mask = rasterize_mask(&[s], 400, 100, 0.0, 0.0);
        for x in (50..350).step_by(10) {
            assert!(mask[50 * 400 + x], "gap at x={x}");
        }
    }

    /// The Rectangle tool must rasterize the whole rect in one stroke.
    #[test]
    fn rectangle_stroke_fills_the_box() {
        let s = MagicStroke {
            points: vec![],
            radius: 0.0,
            erase: false,
            rect: Some([0.2, 0.2, 0.3, 0.4]),
        };
        let mask = rasterize_mask(&[s], 100, 100, 0.0, 0.0);
        assert!(mask[30 * 100 + 40], "inside the rect");
        assert!(!mask[5 * 100 + 5], "outside the rect");
        // Corners clamp to frame bounds, no panic on oversized rect.
        let big = MagicStroke {
            points: vec![],
            radius: 0.0,
            erase: false,
            rect: Some([-0.5, -0.5, 2.0, 2.0]),
        };
        let m2 = rasterize_mask(&[big], 100, 100, 0.0, 0.0);
        assert!(m2[0] && m2[99 * 100 + 99], "oversized rect fills the frame");
    }

    #[test]
    fn shift_buffer_moves_content() {
        // Exercises the production path (shift into a caller-owned buffer).
        let mut s = vec![0u8; 25];
        s[2 * 5 + 2] = 200;
        let mut out = vec![0u8; 25];
        shift_plane_into(&s, &mut out, 5, 5, 1, -1);
        assert_eq!(out[1 * 5 + 3], 200);
        assert_eq!(out[2 * 5 + 2], 0);
    }

    #[test]
    fn blur_spreads_alpha() {
        let mut a = vec![0u8; 25];
        a[12] = 255;
        let b = blur_u8(&a, 5, 5, 1);
        assert!(b[12] < 255);
        assert!(b[12 - 1] > 0);
        assert!(b[12 + 5] > 0);
    }

    #[test]
    fn dilate_grows_region() {
        let mut m = vec![false; 25];
        m[12] = true;
        let d = dilate_bool(&m, 5, 5, 1);
        assert!(d[12] && d[7] && d[17] && d[11] && d[13]);
        assert!(!d[0]);
    }

    #[test]
    fn offset_at_interpolates_and_clamps() {
        let kf = vec![
            MagicKeyframe {
                t: 0.0,
                dx: 0.0,
                dy: 0.0,
                manual: false,
            },
            MagicKeyframe {
                t: 2.0,
                dx: 0.1,
                dy: -0.2,
                manual: false,
            },
        ];
        assert_eq!(offset_at(&kf, 1.0), (0.05, -0.1));
        assert_eq!(offset_at(&kf, -5.0), (0.0, 0.0));
        assert_eq!(offset_at(&kf, 9.0), (0.1, -0.2));
        assert_eq!(offset_at(&[], 3.0), (0.0, 0.0));
    }

    #[test]
    fn cache_hash_changes_with_params() {
        let base = MagicJob {
            source: PathBuf::from("a.mp4"),
            strokes: vec![MagicStroke {
                points: vec![[0.1, 0.1]],
                radius: 0.02,
                erase: false, rect: None,
            }],
            keyframes: vec![],
            anchor_time: 1.0,
            feather: 0.008,
            expand: 0.004,
            accuracy: "medium".into(),
            strength: 1.0,
            scope_in: 0.0,
            scope_out: 0.0,
            engine: "builtin_cpu".into(),
            restoration_strategy: MagicRestorationStrategy::Auto,
            color_op: None,
            removal_mode: None,
            lama_ready: false,
        };
        let mut moved = base.clone();
        moved.strokes[0].points[0][0] += 0.01;
        assert_ne!(base.cache_hash(true), moved.cache_hash(true));
        let mut kf = base.clone();
        kf.keyframes.push(MagicKeyframe {
            t: 1.0,
            dx: 0.02,
            dy: 0.0,
            manual: false,
        });
        assert_ne!(base.cache_hash(true), kf.cache_hash(true));
    }

    /// The engine param is canonicalised: "AI", "LAMA" and "lama" are one
    /// setting and one cache entry, and junk degrades instead of erroring.
    #[test]
    fn engine_param_is_canonicalised() {
        let mk = |engine: &str| -> MagicJob {
            let params = serde_json::json!({
                "strokes": [{ "points": [[0.5, 0.5]], "radius": 0.05 }],
                "engine": engine,
            });
            MagicJob::from_params(Path::new("v.mp4"), &params, vec![]).unwrap()
        };
        assert_eq!(mk("AI").engine, "lama");
        assert_eq!(mk("lama_cpu").engine, "lama");
        assert_eq!(mk("total nonsense").engine, "builtin_cpu");

        // Legacy params carry no engine at all: they must resolve to exactly
        // the remover those projects were already rendered with.
        let legacy = MagicJob::from_params(
            Path::new("v.mp4"),
            &serde_json::json!({ "strokes": [{ "points": [[0.5, 0.5]], "radius": 0.05 }] }),
            vec![],
        )
        .unwrap();
        assert_eq!(legacy.engine, "builtin_cpu");
        assert_eq!(legacy.engine_id(), yx_inpaint::EngineId::BuiltInCpu);
    }

    /* ---- Magic Removal: the one-click menu ------------------------------ */

    /// The three menu choices expand into concrete engine + strategy pairs.
    /// This is the contract the panel mirrors, so it is asserted exhaustively
    /// rather than sampled — a drift here would make the panel describe a
    /// render the engine does not perform.
    #[test]
    fn removal_mode_resolution_table() {
        use MagicRemovalMode::{Ai, Auto, Blur};
        // Smart Blur never needs a model and never flickers.
        assert_eq!(
            resolve_removal_mode(Blur, true),
            ("builtin_cpu", MagicRestorationStrategy::Blur)
        );
        assert_eq!(
            resolve_removal_mode(Blur, false),
            ("builtin_cpu", MagicRestorationStrategy::Blur)
        );
        // AI Erase asks for the model unconditionally, even when it is absent:
        // the renderer then reports why and degrades. Silently substituting the
        // blur would make the button lie about what it did.
        assert_eq!(
            resolve_removal_mode(Ai, true),
            ("lama", MagicRestorationStrategy::Auto)
        );
        assert_eq!(
            resolve_removal_mode(Ai, false),
            ("lama", MagicRestorationStrategy::Auto)
        );
        // Auto follows availability, which is the whole point of the option.
        assert_eq!(
            resolve_removal_mode(Auto, true),
            ("lama", MagicRestorationStrategy::Auto)
        );
        assert_eq!(
            resolve_removal_mode(Auto, false),
            ("builtin_cpu", MagicRestorationStrategy::Blur)
        );
    }

    /// Parsing is forgiving and, crucially, an ABSENT or EMPTY value means "no
    /// shortcut" rather than a default: that is what keeps every project saved
    /// before the menu existed rendering exactly as it did.
    #[test]
    fn removal_mode_param_parsing() {
        assert_eq!(
            MagicRemovalMode::parse(Some("auto")),
            Some(MagicRemovalMode::Auto)
        );
        assert_eq!(
            MagicRemovalMode::parse(Some("  AI ")),
            Some(MagicRemovalMode::Ai)
        );
        assert_eq!(
            MagicRemovalMode::parse(Some("smart-blur")),
            Some(MagicRemovalMode::Blur)
        );
        assert_eq!(
            MagicRemovalMode::parse(Some("erase")),
            Some(MagicRemovalMode::Ai)
        );
        assert_eq!(MagicRemovalMode::parse(None), None);
        assert_eq!(MagicRemovalMode::parse(Some("")), None);
        assert_eq!(MagicRemovalMode::parse(Some("wat")), None);
    }

    /// The menu choice drives the job, and it wins over contradictory advanced
    /// knobs — the menu is the user's whole intent, the knobs are just how it
    /// expands.
    #[test]
    fn removal_mode_drives_job_engine_and_strategy() {
        let mk = |mode: &str| -> MagicJob {
            MagicJob::from_params(
                Path::new("v.mp4"),
                &serde_json::json!({
                    "strokes": [{ "points": [[0.5, 0.5]], "radius": 0.05 }],
                    "engine": "lama",
                    "restorationStrategy": "temporal-textured",
                    "removalMode": mode,
                }),
                vec![],
            )
            .unwrap()
        };
        let blur = mk("blur");
        assert_eq!(blur.engine, "builtin_cpu");
        assert_eq!(blur.restoration_strategy, MagicRestorationStrategy::Blur);
        assert_eq!(blur.removal_mode, Some(MagicRemovalMode::Blur));

        let ai = mk("ai");
        assert_eq!(ai.engine, "lama");
        assert_eq!(ai.restoration_strategy, MagicRestorationStrategy::Auto);
        assert_eq!(ai.removal_mode, Some(MagicRemovalMode::Ai));
    }

    /// Backward compatibility: without `removalMode`, the explicit engine +
    /// strategy pair is kept byte-for-byte. An empty string (what an advanced
    /// edit writes to opt back out) behaves the same way.
    #[test]
    fn legacy_params_without_removal_mode_are_untouched() {
        let job = MagicJob::from_params(
            Path::new("v.mp4"),
            &serde_json::json!({
                "strokes": [{ "points": [[0.5, 0.5]], "radius": 0.05 }],
                "engine": "lama",
                "restorationStrategy": "temporal-textured",
            }),
            vec![],
        )
        .unwrap();
        assert_eq!(job.engine, "lama");
        assert_eq!(job.restoration_strategy, MagicRestorationStrategy::Temporal);
        assert_eq!(job.removal_mode, None);

        let opt_out = MagicJob::from_params(
            Path::new("v.mp4"),
            &serde_json::json!({
                "strokes": [{ "points": [[0.5, 0.5]], "radius": 0.05 }],
                "engine": "lama",
                "restorationStrategy": "blur",
                "removalMode": "",
            }),
            vec![],
        )
        .unwrap();
        assert_eq!(opt_out.engine, "lama");
        assert_eq!(opt_out.restoration_strategy, MagicRestorationStrategy::Blur);
        assert_eq!(opt_out.removal_mode, None);
    }

    /// Different menu choices are different results and must never share a
    /// sidecar. So must the *same* choice on a machine where the AI model was
    /// installed in between — otherwise the degraded render is reused forever
    /// and the newly installed AI never runs.
    #[test]
    fn removal_mode_separates_cache_entries() {
        let mk = |mode: &str, lama: bool| -> MagicJob {
            let mut job = MagicJob::from_params(
                Path::new("v.mp4"),
                &serde_json::json!({
                    "strokes": [{ "points": [[0.5, 0.5]], "radius": 0.05 }],
                    "removalMode": mode,
                }),
                vec![],
            )
            .unwrap();
            // Availability is probed from disk in production; pin it here so
            // the assertion does not depend on whether a model is installed.
            job.lama_ready = lama;
            job
        };
        let blur = mk("blur", false);
        let ai_without_model = mk("ai", false);
        let ai_with_model = mk("ai", true);
        assert_ne!(blur.cache_hash(true), ai_without_model.cache_hash(true));
        assert_ne!(
            ai_without_model.cache_hash(true),
            ai_with_model.cache_hash(true)
        );
        // Same inputs stay stable (the key is a hash, not a counter).
        assert_eq!(ai_with_model.cache_hash(true), mk("ai", true).cache_hash(true));
    }

    /// Switching the engine must invalidate the cache: LaMa's pixels are not
    /// the built-in engine's pixels and one must never be served for the other.
    #[test]
    fn engine_is_part_of_the_cache_key() {
        let params = serde_json::json!({
            "strokes": [{ "points": [[0.5, 0.5]], "radius": 0.05 }],
        });
        let base = MagicJob::from_params(Path::new("v.mp4"), &params, vec![]).unwrap();
        let mut lama = base.clone();
        lama.engine = "lama".into();
        assert_ne!(
            base.cache_hash(true),
            lama.cache_hash(true),
            "an engine change must produce a different sidecar key"
        );
        assert_eq!(lama.engine_id(), yx_inpaint::EngineId::Lama);
    }

    #[test]
    fn restoration_strategy_is_parsed_and_changes_cache_identity() {
        let base = serde_json::json!({
            "strokes": [{ "points": [[0.5, 0.5]], "radius": 0.05 }],
            "restorationStrategy": "ai",
        });
        let legacy_temporal = serde_json::json!({
            "strokes": [{ "points": [[0.5, 0.5]], "radius": 0.05 }],
            "restorationStrategy": "temporal",
        });
        let textured = serde_json::json!({
            "strokes": [{ "points": [[0.5, 0.5]], "radius": 0.05 }],
            "restorationStrategy": "temporal-textured",
        });
        let existing = MagicJob::from_params(Path::new("v.mp4"), &base, vec![]).unwrap();
        let legacy_temporal = MagicJob::from_params(Path::new("v.mp4"), &legacy_temporal, vec![]).unwrap();
        let textured = MagicJob::from_params(Path::new("v.mp4"), &textured, vec![]).unwrap();
        // Legacy `temporal` upgrades to the guaranteed-no-flicker blur mode.
        assert_eq!(existing.restoration_strategy, MagicRestorationStrategy::Auto);
        assert_eq!(legacy_temporal.restoration_strategy, MagicRestorationStrategy::Blur);
        // The textured temporal mode is still reachable via an explicit value.
        assert_eq!(textured.restoration_strategy, MagicRestorationStrategy::Temporal);
        assert_ne!(
            existing.cache_hash(true),
            legacy_temporal.cache_hash(true),
            "changing strategy must invalidate a rendered sidecar"
        );
        assert_ne!(
            legacy_temporal.cache_hash(true),
            textured.cache_hash(true),
            "blur and textured-temporal must be distinct sidecars"
        );
    }

    /// A LaMa job on a machine that cannot run LaMa must STILL be renderable:
    /// it degrades to the existing remover and says why. It must never fail
    /// the job, and it must never attempt to fetch anything.
    #[test]
    fn unreadable_engine_degrades_and_explains_itself() {
        let params = serde_json::json!({
            "strokes": [{ "points": [[0.5, 0.5]], "radius": 0.05 }],
            "engine": "lama",
            "restorationStrategy": "ai",
        });
        let job = MagicJob::from_params(Path::new("v.mp4"), &params, vec![]).unwrap();
        let (p, notice) = ai_inpainter_for(&job);
        if p.is_none() {
            // This build has no LaMa weights/runtime — the expected default.
            let msg = notice.unwrap_or_default();
            assert!(
                msg.contains("AI model not installed")
                    || msg.contains("AI runtime unavailable")
                    || msg.contains("unsupported"),
                "degradation must state the reason, got: {msg:?}"
            );
        }

        // The built-in engine takes the existing path with no complaint.
        let plain = MagicJob::from_params(
            Path::new("v.mp4"),
            &serde_json::json!({ "strokes": [{ "points": [[0.5, 0.5]], "radius": 0.05 }] }),
            vec![],
        )
        .unwrap();
        let (p2, notice2) = ai_inpainter_for(&plain);
        assert!(p2.is_none(), "built-in uses the existing remover");
        assert!(notice2.is_none(), "no degradation to explain");
    }

    #[test]
    fn job_from_params_parses_frontend_shape() {
        let params = serde_json::json!({
            "strokes": [{ "points": [[0.2, 0.3]], "radius": 0.03, "erase": false }],
            "anchorTime": 1.5,
            "feather": 0.01,
            "expand": 0.005,
            "trackingAccuracy": "high",
            "removalStrength": 80
        });
        let job = MagicJob::from_params(Path::new("v.mp4"), &params, vec![]).unwrap();
        assert_eq!(job.strokes.len(), 1);
        assert!((job.anchor_time - 1.5).abs() < 1e-9);
        assert_eq!(job.accuracy, "high");
        assert!((job.strength - 0.8).abs() < 1e-9);
        assert!(MagicJob::from_params(Path::new("v.mp4"), &serde_json::json!({}), vec![]).is_err());
    }

    #[test]
    fn scope_parses_and_degenerates_to_full_media() {
        let base = serde_json::json!({
            "strokes": [{ "points": [[0.5, 0.5]], "radius": 0.05, "erase": false }],
        });
        let unscoped = MagicJob::from_params(Path::new("v.mp4"), &base, vec![]).unwrap();
        assert!(!unscoped.is_scoped());
        let (s, e) = unscoped.window(120.0);
        assert_eq!((s, e), (0.0, 120.0));

        let scoped_params = serde_json::json!({
            "strokes": [{ "points": [[0.5, 0.5]], "radius": 0.05, "erase": false }],
            "scopeIn": 10.0,
            "scopeOut": 15.5
        });
        let scoped = MagicJob::from_params(Path::new("v.mp4"), &scoped_params, vec![]).unwrap();
        assert!(scoped.is_scoped());
        assert!((scoped.scope_in - 10.0).abs() < 1e-9);
        assert!((scoped.scope_out - 15.5).abs() < 1e-9);
        let (s, e) = scoped.window(120.0);
        assert!((s - 10.0).abs() < 1e-9 && (e - 15.5).abs() < 1e-9);

        // Inverted / degenerate ranges must not trip is_scoped.
        let inverted = MagicJob::from_params(
            Path::new("v.mp4"),
            &serde_json::json!({
                "strokes": [{ "points": [[0.5, 0.5]], "radius": 0.05, "erase": false }],
                "scopeIn": 9.0,
                "scopeOut": 9.0
            }),
            vec![],
        )
        .unwrap();
        assert!(!inverted.is_scoped());
    }

    #[test]
    fn cache_hash_changes_with_scope() {
        let base = MagicJob {
            source: PathBuf::from("a.mp4"),
            strokes: vec![MagicStroke {
                points: vec![[0.1, 0.1]],
                radius: 0.02,
                erase: false, rect: None,
            }],
            keyframes: vec![],
            anchor_time: 1.0,
            feather: 0.008,
            expand: 0.004,
            accuracy: "medium".into(),
            strength: 1.0,
            scope_in: 0.0,
            scope_out: 0.0,
            engine: "builtin_cpu".into(),
            restoration_strategy: MagicRestorationStrategy::Auto,
            color_op: None,
            removal_mode: None,
            lama_ready: false,
        };
        let mut scoped = base.clone();
        scoped.scope_in = 10.0;
        scoped.scope_out = 15.0;
        assert_ne!(base.cache_hash(true), scoped.cache_hash(true));
        // Same scope twice = stable key (cache hit across identical clips).
        assert_eq!(scoped.cache_hash(true), scoped.clone().cache_hash(true));
    }

    /// End-to-end proof that a scoped job only touches its window: generate a
    /// 10 s test clip, track+render with scope [2 s, 4 s], and measure the
    /// sidecar. Needs a reachable ffmpeg (e.g. the bundled one on PATH):
    /// `PATH="apps/desktop/src-tauri/bin:$PATH" cargo test -p yx-media \
    ///  scoped_job_renders_only_its_window -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn scoped_job_renders_only_its_window() {
        let dir = std::env::temp_dir().join(format!("yx_magic_scope_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src10s.mp4");
        let mut gen = command_ffmpeg();
        gen.args([
            "-v",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=duration=10:size=320x240:rate=30",
            "-pix_fmt",
            "yuv420p",
            "-y",
        ])
        .arg(&src);
        assert!(
            gen.status().expect("ffmpeg spawn").success(),
            "test media generation failed"
        );

        let mut job = MagicJob {
            source: src.clone(),
            strokes: vec![MagicStroke {
                points: vec![[0.5, 0.5]],
                radius: 0.08,
                erase: false, rect: None,
            }],
            keyframes: vec![],
            anchor_time: 2.5,
            feather: 0.008,
            expand: 0.004,
            accuracy: "low".into(),
            strength: 1.0,
            scope_in: 2.0,
            scope_out: 4.0,
            engine: "builtin_cpu".into(),
            restoration_strategy: MagicRestorationStrategy::Auto,
            color_op: None,
            removal_mode: None,
            lama_ready: false,
        };

        // Tracking stays inside the window (keyframe times are source-absolute).
        let kf = track_mask(&job, None, &|_, _| {}).unwrap();
        assert!(!kf.is_empty());
        let tmin = kf.iter().map(|k| k.t).fold(f64::INFINITY, f64::min);
        let tmax = kf.iter().map(|k| k.t).fold(f64::NEG_INFINITY, f64::max);
        assert!(tmin >= 2.0 - 1e-3, "tracked before window start: {tmin}");
        assert!(tmax <= 4.0 + 0.2, "tracked past window end: {tmax}");

        // The scoped sidecar covers only the ~2 s window, not the 10 s source.
        let out = dir.join("scoped.mp4");
        render_inpaint(&job, &out, None, &|_, _, _| {}).unwrap();
        let info = probe_media(&out)
            .map_err(|e| e.to_string())
            .expect("probe scoped sidecar");
        assert!(
            info.duration > 1.2 && info.duration < 3.2,
            "scoped sidecar should cover only the ~2 s window, got {:.2}s",
            info.duration
        );

        // Unscoped sanity: the same job without a scope covers the whole media.
        job.scope_in = 0.0;
        job.scope_out = 0.0;
        let full = dir.join("full.mp4");
        render_inpaint(&job, &full, None, &|_, _, _| {}).unwrap();
        let finfo = probe_media(&full)
            .map_err(|e| e.to_string())
            .expect("probe unscoped sidecar");
        assert!(
            finfo.duration > 8.5,
            "unscoped render should cover the full media, got {:.2}s",
            finfo.duration
        );

        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
        let _ = std::fs::remove_file(&full);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Brute-force reference for the plane shift: destination (x, y) reads
    /// source (x - sx, y - sy), zero outside the overlap.
    fn reference_shift_u8(src: &[u8], w: usize, h: usize, sx: i64, sy: i64) -> Vec<u8> {
        let mut out = vec![0u8; w * h];
        for y in 0..h as i64 {
            for x in 0..w as i64 {
                let (nx, ny) = (x - sx, y - sy);
                if nx >= 0 && nx < w as i64 && ny >= 0 && ny < h as i64 {
                    out[y as usize * w + x as usize] = src[ny as usize * w + nx as usize];
                }
            }
        }
        out
    }

    fn reference_shift_bool(src: &[bool], w: usize, h: usize, sx: i64, sy: i64) -> Vec<bool> {
        let mut out = vec![false; w * h];
        for y in 0..h as i64 {
            for x in 0..w as i64 {
                let (nx, ny) = (x - sx, y - sy);
                if nx >= 0 && nx < w as i64 && ny >= 0 && ny < h as i64 {
                    out[y as usize * w + x as usize] = src[ny as usize * w + nx as usize];
                }
            }
        }
        out
    }

    /// The row-wise shift must be pixel-identical to the per-pixel reference
    /// for EVERY offset in and around the frame.
    ///
    /// The mask is shifted on every frame the tracked object moves, so a
    /// one-pixel error here is not a rounding detail — it silently offsets
    /// the removal region for the whole clip (the "mask drifting" class of
    /// bug). Sizes are deliberately odd: the boolean mask is bit-packed, so a
    /// row length that is not a multiple of 8 is where an indexing bug hides.
    #[test]
    fn shift_matches_reference_for_every_offset() {
        for (w, h) in [(1usize, 1usize), (7, 5), (8, 8), (9, 4), (16, 3), (13, 11)] {
            let src: Vec<u8> = (0..w * h).map(|i| ((i * 7 + 3) % 251) as u8).collect();
            let srcb: Vec<bool> = (0..w * h).map(|i| (i * 5 + 1) % 7 < 3).collect();
            let (wi, hi) = (w as i64, h as i64);
            for sx in -(wi + 2)..=(wi + 2) {
                for sy in -(hi + 2)..=(hi + 2) {
                    let want = reference_shift_u8(&src, w, h, sx, sy);
                    let mut got = vec![0u8; w * h];
                    shift_plane_into(&src, &mut got, w, h, sx, sy);
                    assert_eq!(got, want, "u8 shift mismatch w={w} h={h} sx={sx} sy={sy}");

                    let wantb = reference_shift_bool(&srcb, w, h, sx, sy);
                    let mut gotb = vec![false; w * h];
                    shift_plane_bool_into(&srcb, &mut gotb, w, h, sx, sy);
                    assert_eq!(
                        gotb, wantb,
                        "bool shift mismatch w={w} h={h} sx={sx} sy={sy}"
                    );
                }
            }
        }
    }

    /// Reusing one output buffer across frames must not leave residue from the
    /// previous shift — the render loop now keeps these buffers alive for the
    /// whole clip, so a missing clear would smear the old mask position into
    /// the new frame.
    #[test]
    fn reused_shift_buffers_leave_no_residue() {
        let (w, h) = (9usize, 7usize);
        let src: Vec<u8> = (0..w * h).map(|i| (i % 251) as u8).collect();
        let srcb: Vec<bool> = (0..w * h).map(|i| i % 3 == 0).collect();

        let mut buf = vec![0u8; w * h];
        let mut bufb = vec![false; w * h];

        // First shift writes a partial overlap.
        shift_plane_into(&src, &mut buf, w, h, 4, 3);
        shift_plane_bool_into(&srcb, &mut bufb, w, h, 4, 3);

        // A zero shift into the SAME buffers must reproduce the source exactly.
        shift_plane_into(&src, &mut buf, w, h, 0, 0);
        shift_plane_bool_into(&srcb, &mut bufb, w, h, 0, 0);
        assert_eq!(buf, src, "reused alpha buffer kept residue");
        assert_eq!(bufb, srcb, "reused binary buffer kept residue");

        // And shifting fully out of frame must clear, not keep, the content.
        shift_plane_into(&src, &mut buf, w, h, w as i64 + 5, 0);
        assert!(
            buf.iter().all(|v| *v == 0),
            "a fully out-of-frame shift must produce an empty mask"
        );
    }

    fn ffmpeg_available() -> bool {
        command_ffmpeg()
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok()
    }

    /// The cleanup guard itself: armed deletes, disarmed keeps.
    ///
    /// Deterministic and dependency-free — this is the exact mechanism the
    /// cancelled-render test below relies on, so it is worth pinning on its
    /// own. "Disarm on success" is the half that would silently destroy a
    /// finished render if it regressed.
    #[test]
    fn cleanup_guard_removes_armed_files_only() {
        let dir = std::env::temp_dir().join(format!("yx_guard_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let armed = dir.join("armed.tmp.mp4");
        std::fs::write(&armed, b"partial").unwrap();
        {
            let _guard = RemoveOnDrop {
                path: &armed,
                armed: true,
            };
        }
        assert!(
            !armed.exists(),
            "an armed guard must delete the file on drop"
        );

        let kept = dir.join("kept.mp4");
        std::fs::write(&kept, b"finished").unwrap();
        {
            let mut guard = RemoveOnDrop {
                path: &kept,
                armed: true,
            };
            guard.armed = false; // success path
        }
        assert!(kept.exists(), "a disarmed guard must keep the file");

        // A guard whose path was never created must not panic.
        let missing = dir.join("never-written.mp4");
        {
            let _guard = RemoveOnDrop {
                path: &missing,
                armed: true,
            };
        }
        assert!(!missing.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A cancelled render must not leave its partial output behind.
    ///
    /// `render_inpaint` writes straight to the caller's path, and only its
    /// "encoder exited non-zero" branch used to delete it. Cancelling (the
    /// user pressing Cancel, or switching clips mid-render) returned from the
    /// frame loop *before* that cleanup, so every cancelled Magic Remove left
    /// a partial `.tmp.mp4` in the derived cache — invisible, unreclaimable,
    /// and up to hundreds of MB for a 4K clip.
    ///
    /// A Recolor job parses from the frontend's `colorOp` shape and lands on
    /// `job.color_op`. A malformed color op must NOT fail the job — it degrades
    /// to a removal (None) so a hand-edited project still runs.
    #[test]
    fn recolor_op_parses_through_from_params() {
        let params = serde_json::json!({
            "strokes": [{ "points": [[0.5, 0.5]], "radius": 0.05 }],
            "colorOp": {
                "from": [10, 42, 107],
                "to": [111, 183, 255],
                "tolerance": 0.45,
                "strength": 1.0
            }
        });
        let job = MagicJob::from_params(Path::new("v.mp4"), &params, vec![]).unwrap();
        let op = job.color_op.expect("colorOp should parse");
        assert_eq!(op.to, [111, 183, 255]);
        assert_eq!(op.from, Some([10, 42, 107]));
        assert!((op.tolerance - 0.45).abs() < 1e-9);
        assert!((op.strength - 1.0).abs() < 1e-9);

        // Defaults apply when fields are missing.
        let minimal = serde_json::json!({
            "strokes": [{ "points": [[0.5, 0.5]], "radius": 0.05 }],
            "colorOp": { "to": [255, 0, 0] }
        });
        let job2 = MagicJob::from_params(Path::new("v.mp4"), &minimal, vec![]).unwrap();
        let op2 = job2.color_op.unwrap();
        assert_eq!(op2.to, [255, 0, 0]);
        assert_eq!(op2.from, None);
        assert!((op2.tolerance - 0.45).abs() < 1e-9);
        assert!((op2.strength - 1.0).abs() < 1e-9);

        // A broken color op is dropped, not fatal.
        let broken = serde_json::json!({
            "strokes": [{ "points": [[0.5, 0.5]], "radius": 0.05 }],
            "colorOp": { "to": "not-a-color" }
        });
        let job3 = MagicJob::from_params(Path::new("v.mp4"), &broken, vec![]).unwrap();
        assert!(job3.color_op.is_none(), "malformed colorOp must degrade to removal");
    }

    /// The recolor transform is a pure function of (pixel, alpha, op): the same
    /// frame yields the same pixels no matter what was rendered before it. With
    /// no cross-frame state there is nothing to drift, which is precisely why a
    /// recolor cannot flicker.
    #[test]
    fn recolor_is_stateless_and_deterministic() {
        let (w, h) = (32usize, 32usize);
        let (frame, _binary, alpha) = blur_case(w, h, 200, 20);
        let op = MagicColorOp {
            from: Some([20, 20, 20]),
            to: [240, 240, 240],
            tolerance: 0.45,
            strength: 1.0,
        };
        let run = |f: &[u8]| -> Vec<u8> {
            let mut out = f.to_vec();
            apply_color_op(&op, f, &mut out, &alpha, w, h);
            out
        };
        let a = frame.clone();
        let b: Vec<u8> = a.iter().map(|v| v.wrapping_add(11)).collect();
        // Same input, fresh output each time -> identical.
        assert_eq!(run(&a), run(&a), "repeating a frame must be stable");
        // Per-pixel purity: the result depends only on the current frame, so
        // order cannot matter. Re-running B matches the first time B was seen
        // (i.e. B rendered before vs. after A gives the same pixels).
        assert_eq!(run(&b), run(&b), "the transform must be deterministic per input");
        // A pixel outside the mask keeps its source value exactly in both runs.
        let corner = (2 * w + 2) * 3;
        assert_eq!(run(&a)[corner], a[corner]);
        assert_eq!(run(&b)[corner], b[corner]);
    }

    /// "deep blue -> light blue" actually lifts the lightness of a masked pixel
    /// toward the target, while a pixel far from `from` (outside the soft match)
    /// is left essentially untouched.
    #[test]
    fn recolor_deep_blue_becomes_light_blue() {
        let (w, h) = (32usize, 32usize);
        let (mut frame, _binary, alpha) = blur_case(w, h, 200, 20);
        // Paint the masked hole deep blue.
        for y in 12..20 {
            for x in 12..20 {
                let o = (y * w + x) * 3;
                frame[o] = 8;
                frame[o + 1] = 30;
                frame[o + 2] = 90;
            }
        }
        let op = MagicColorOp {
            from: Some([8, 30, 90]), // deep blue
            to: [120, 190, 255],     // light blue
            tolerance: 0.45,
            strength: 1.0,
        };
        let mut out = frame.clone();
        apply_color_op(&op, &frame, &mut out, &alpha, w, h);

        let centre = (16 * w + 16) * 3;
        // Target light blue has a high blue channel -> output must be clearly
        // lifted toward light blue from the original deep blue (90 -> >200).
        assert!(
            out[centre + 2] > 200,
            "deep blue must lift toward light blue, got {}",
            out[centre + 2]
        );
        assert!(
            out[centre] > 80,
            "red channel should rise toward the target, got {}",
            out[centre]
        );
        // Pixels outside the mask (far corner) are unchanged exactly.
        let corner = (2 * w + 2) * 3;
        assert_eq!(out[corner], frame[corner], "outside the mask must be unchanged");
    }

    /// A recolor job is a distinct cache entry from a removal with the same
    /// mask, and changing `to` invalidates the cache.
    #[test]
    fn color_op_changes_the_cache_key() {
        let mk = |to: [u8; 3]| -> MagicJob {
            MagicJob {
                source: PathBuf::from("a.mp4"),
                strokes: vec![MagicStroke {
                    points: vec![[0.5, 0.5]],
                    radius: 0.05,
                    erase: false,
                    rect: None,
                }],
                keyframes: vec![],
                anchor_time: 1.0,
                feather: 0.008,
                expand: 0.004,
                accuracy: "medium".into(),
                strength: 1.0,
                scope_in: 0.0,
                scope_out: 0.0,
                engine: "builtin_cpu".into(),
                restoration_strategy: MagicRestorationStrategy::Auto,
                color_op: Some(MagicColorOp {
                    from: None,
                    to,
                    tolerance: 0.45,
                    strength: 1.0,
                }),
                removal_mode: None,
                lama_ready: false,
            }
        };
        let remove = MagicJob {
            source: PathBuf::from("a.mp4"),
            strokes: vec![MagicStroke {
                points: vec![[0.5, 0.5]],
                radius: 0.05,
                erase: false,
                rect: None,
            }],
            keyframes: vec![],
            anchor_time: 1.0,
            feather: 0.008,
            expand: 0.004,
            accuracy: "medium".into(),
            strength: 1.0,
            scope_in: 0.0,
            scope_out: 0.0,
            engine: "builtin_cpu".into(),
            restoration_strategy: MagicRestorationStrategy::Auto,
            color_op: None,
            removal_mode: None,
            lama_ready: false,
        };
        let blue = mk([111, 183, 255]);
        let red = mk([255, 0, 0]);
        assert_ne!(
            remove.cache_hash(true),
            blue.cache_hash(true),
            "a recolor must differ from a removal with the same mask"
        );
        assert_ne!(
            blue.cache_hash(true),
            red.cache_hash(true),
            "a different target color must produce a different sidecar"
        );
        assert_eq!(
            blue.cache_hash(true),
            blue.clone().cache_hash(true),
            "identical recolor jobs must be cache-stable"
        );
    }

    /// Cancelling up-front makes this deterministic: the guard has to hold on
    /// the very first loop iteration.
    #[test]
    fn cancelled_render_removes_its_partial_output() {
        if !ffmpeg_available() {
            eprintln!("skipping: ffmpeg not on PATH");
            return;
        }
        let dir = std::env::temp_dir().join(format!("yx_magic_cancel_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.mp4");
        let mut gen = command_ffmpeg();
        gen.args([
            "-v",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=duration=2:size=160x120:rate=15",
            "-pix_fmt",
            "yuv420p",
            "-y",
        ])
        .arg(&src);
        assert!(
            gen.status().expect("ffmpeg spawn").success(),
            "test media generation failed"
        );

        let job = MagicJob {
            source: src.clone(),
            strokes: vec![MagicStroke {
                points: vec![[0.5, 0.5]],
                radius: 0.1,
                erase: false, rect: None,
            }],
            keyframes: vec![],
            anchor_time: 0.0,
            feather: 0.008,
            expand: 0.004,
            accuracy: "low".into(),
            strength: 1.0,
            scope_in: 0.0,
            scope_out: 0.0,
            engine: "builtin_cpu".into(),
            restoration_strategy: MagicRestorationStrategy::Auto,
            color_op: None,
            removal_mode: None,
            lama_ready: false,
        };

        let out = dir.join("cancelled.tmp.mp4");
        let cancel = AtomicBool::new(true);
        let result = render_inpaint(&job, &out, Some(&cancel), &|_, _, _| {});
        assert!(
            result.is_err(),
            "a pre-cancelled render must report an error"
        );
        assert!(
            !out.exists(),
            "a cancelled render left {} bytes of partial output behind",
            std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression test for the freeze-then-snap staircase.
    ///
    /// The gated design used to hold the repair at one level for a run of
    /// frames and then jump by the whole accumulated drift at once — measured
    /// on real footage as a flat run (delta ~0.003) followed by a +6.5 level
    /// step while the background itself moved under 1 level per frame. That
    /// reads as a flashing light. Propagation has to move every frame.
    #[test]
    fn temporal_restorer_tracks_a_drifting_background_without_freezing() {
        let (w, h) = (32usize, 32usize);
        let mut binary = vec![false; w * h];
        let mut alpha = vec![0u8; w * h];
        for y in 12..20 {
            for x in 12..20 {
                binary[y * w + x] = true;
                alpha[y * w + x] = 255;
            }
        }
        // Flat background at `level`, with a bright logo painted over the mask
        // so the reconstruction has to come from the ring, not the artifact.
        let frame = |level: u8| {
            let mut f = vec![level; w * h * 3];
            for y in 12..20 {
                for x in 12..20 {
                    let o = (y * w + x) * 3;
                    f[o] = 250;
                    f[o + 1] = 250;
                    f[o + 2] = 250;
                }
            }
            f
        };

        let mut restorer = TemporalBackgroundRestorer::new(&binary, w, h);
        let center = (16 * w + 16) * 3;
        let mut previous: Option<u8> = None;
        let mut worst_lag = 0i32;
        for step in 0..10u32 {
            let level = 40u8 + (step as u8) * 2;
            let f = frame(level);
            let mut out = f.clone();
            restorer.process_frame(&f, None, &mut out, &alpha, &binary, w, h, 64, 1.0);
            let got = out[center];
            worst_lag = worst_lag.max((got as i32 - level as i32).abs());
            if let Some(prev) = previous {
                let delta = (got as i32 - prev as i32).abs();
                assert!(
                    delta >= 1,
                    "frame {step}: repair froze (delta {delta}) at level {level}; \
                     it must follow the background every frame, not hold and snap"
                );
                assert!(
                    delta <= 4,
                    "frame {step}: repair snapped by {delta} levels; \
                     a 2-level background drift must not turn into a jump"
                );
            }
            previous = Some(got);
        }
        assert!(
            worst_lag <= 2,
            "smoothing must not leave a standing brightness offset (worst {worst_lag})"
        );
    }

    /// Build a bright background with a dark block ("logo") in the middle and
    /// return (frame, dilated binary, feathered alpha).
    fn blur_case(w: usize, h: usize, bg: u8, logo: u8) -> (Vec<u8>, Vec<bool>, Vec<u8>) {
        let mut frame = vec![bg; w * h * 3];
        let (mx0, my0, mx1, my1) = (w / 2 - 5, h / 2 - 5, w / 2 + 5, h / 2 + 5);
        let mut binary = vec![false; w * h];
        for y in my0..my1 {
            for x in mx0..mx1 {
                binary[y * w + x] = true;
                let o = (y * w + x) * 3;
                frame[o] = logo;
                frame[o + 1] = logo;
                frame[o + 2] = logo;
            }
        }
        let alpha: Vec<u8> = binary.iter().map(|v| if *v { 255 } else { 0 }).collect();
        (frame, binary, alpha)
    }

    #[test]
    fn stable_blur_filler_replaces_the_hole_with_the_surrounding_level() {
        let (w, h) = (64usize, 64usize);
        let (frame, binary, alpha) = blur_case(w, h, 200, 20);
        let mut out = frame.clone();
        let mut filler = StableBlurFiller::new(&binary, w, h);
        filler.process_frame(&frame, &mut out, &alpha, &binary, w, h, 1.0);

        let centre = (32 * w + 32) * 3;
        assert!(
            out[centre] > 150,
            "the hole must take the surrounding level, got {} (logo is 20)",
            out[centre]
        );
        // Outside the mask nothing may move: weight 1 makes the blend the
        // identity there, which is what keeps the edges invisible.
        let corner = (2 * w + 2) * 3;
        assert_eq!(
            out[corner], frame[corner],
            "pixels outside the mask must be untouched"
        );
    }

    #[test]
    fn stable_blur_filler_is_state_free() {
        let (w, h) = (48usize, 48usize);
        let (a, binary, alpha) = blur_case(w, h, 180, 30);
        let b: Vec<u8> = a.iter().map(|v| v.wrapping_add(7)).collect();

        let run = |seq: &[&Vec<u8>]| -> Vec<Vec<u8>> {
            let mut filler = StableBlurFiller::new(&binary, w, h);
            seq.iter()
                .map(|f| {
                    let mut out = (*f).clone();
                    filler.process_frame(f, &mut out, &alpha, &binary, w, h, 1.0);
                    out
                })
                .collect()
        };
        // Same frame, different histories -> identical output. A state-free
        // filler cannot be influenced by what it saw before.
        let first = run(&[&a, &b]);
        let second = run(&[&b, &a]);
        assert_eq!(
            first[0], second[1],
            "processing frame A first vs. after B must give the same pixels"
        );
        assert_eq!(first[1], second[0], "same for frame B");
        let third = run(&[&a, &a, &a]);
        assert_eq!(
            third[0], third[2],
            "repeating a frame must not drift the result"
        );
    }

    /// The property that actually answers "it flickers": a convex combination
    /// cannot amplify change, so the repair may never move more than the source
    /// does. This is a guarantee, not a tuning result.
    #[test]
    fn stable_blur_filler_never_changes_more_than_the_source() {
        let (w, h) = (48usize, 48usize);
        let (a, binary, alpha) = blur_case(w, h, 180, 30);
        // Perturb every pixel by a bounded amount (worst-case frame-to-frame
        // difference), including a hard cut inside the hole.
        let mut b = a.clone();
        let mut rng = 0x2545F491_4EF6AA45u64;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let mut src_max: i32 = 0;
        for v in b.iter_mut() {
            let d = (next() % 25) as i32 - 12; // |d| <= 12
            src_max = src_max.max(d.abs());
            *v = (*v as i32 + d).clamp(0, 255) as u8;
        }

        let fill = |f: &Vec<u8>| -> Vec<u8> {
            let mut filler = StableBlurFiller::new(&binary, w, h);
            let mut out = f.clone();
            filler.process_frame(f, &mut out, &alpha, &binary, w, h, 1.0);
            out
        };
        let fa = fill(&a);
        let fb = fill(&b);

        let mut out_max: i32 = 0;
        for y in (h / 2 - 4)..(h / 2 + 4) {
            for x in (w / 2 - 4)..(w / 2 + 4) {
                let o = (y * w + x) * 3;
                for k in 0..3 {
                    out_max = out_max.max((fa[o + k] as i32 - fb[o + k] as i32).abs());
                }
            }
        }
        assert!(
            out_max <= src_max,
            "the repair moved by {out_max} while the source moved by at most \
             {src_max}; a convex fill must attenuate change, never amplify it"
        );
    }

    #[test]
    fn temporal_restorer_reuses_a_previous_observation_when_the_mask_moves() {
        let (w, h) = (32usize, 32usize);
        // Gradient background, so a real previous-frame observation is
        // distinguishable from the ray estimate built from the current frame.
        let scene = |mask: (usize, usize)| -> Vec<u8> {
            let mut f = vec![0u8; w * h * 3];
            for y in 0..h {
                for x in 0..w {
                    let v = (x as u8).saturating_mul(8);
                    let o = (y * w + x) * 3;
                    f[o] = v;
                    f[o + 1] = v;
                    f[o + 2] = v;
                }
            }
            for y in 12..20 {
                for x in mask.0..mask.1 {
                    let o = (y * w + x) * 3;
                    f[o] = 250;
                    f[o + 1] = 250;
                    f[o + 2] = 250;
                }
            }
            f
        };
        let mask = |mx0: usize, mx1: usize| -> (Vec<bool>, Vec<u8>) {
            let mut binary = vec![false; w * h];
            let mut alpha = vec![0u8; w * h];
            for y in 12..20 {
                for x in mx0..mx1 {
                    binary[y * w + x] = true;
                    alpha[y * w + x] = 255;
                }
            }
            (binary, alpha)
        };

        let (b1, a1) = mask(12, 18);
        let (b2, a2) = mask(13, 19);
        let mut restorer = TemporalBackgroundRestorer::new(&b1, w, h);

        let f1 = scene((12, 18));
        let mut out = f1.clone();
        restorer.process_frame(&f1, None, &mut out, &a1, &b1, w, h, 64, 1.0);
        assert_eq!(restorer.observations, 0, "there is no previous frame yet");

        let f2 = scene((13, 19));
        let mut out = f2.clone();
        restorer.process_frame(&f2, None, &mut out, &a2, &b2, w, h, 64, 1.0);
        assert!(
            restorer.observations > 0,
            "pixels the mask just moved onto were unmasked in the previous frame, \
             so the real background there must be reused"
        );

        let before = restorer.observations;
        let f3 = scene((13, 19));
        let mut out = f3.clone();
        restorer.process_frame(&f3, None, &mut out, &a2, &b2, w, h, 64, 1.0);
        assert_eq!(
            restorer.observations, before,
            "a static mask has no newly covered pixel, so nothing may be borrowed"
        );
    }

    /// Regression test for the "visible box that flickers".
    ///
    /// The 8-ray estimate only samples the pixels immediately outside the mask,
    /// so its mean drifts away from the true surrounding level — on real footage
    /// that left the repair ~3.3 levels off on average and swinging by up to 6.5
    /// levels in a single frame. Pinning the interior to the surrounding level
    /// (`delta = target - mean(estimates)`, faded out at the boundary) is what
    /// removes it. Here the ray samples are deliberately dark while the real
    /// background is bright, so an unpinned interior would sit ~155 levels low.
    #[test]
    fn temporal_restorer_pins_the_interior_to_the_surrounding_level() {
        let (w, h) = (64usize, 64usize);
        let bg: u8 = 200;
        // Dark shell the rays will hit first.
        let shell: u8 = 40;
        let mx0 = 26usize;
        let my0 = 26usize;
        let mx1 = 38usize;
        let my1 = 38usize;

        let mut binary = vec![false; w * h];
        let mut alpha = vec![0u8; w * h];
        for y in my0..my1 {
            for x in mx0..mx1 {
                binary[y * w + x] = true;
                alpha[y * w + x] = 255;
            }
        }
        let mut frame = vec![bg; w * h * 3];
        // Paint the 2px shell just outside the mask; everything beyond stays
        // at the real background level.
        for y in (my0 - 2)..(my1 + 2) {
            for x in (mx0 - 2)..(mx1 + 2) {
                if !binary[y * w + x] {
                    let o = (y * w + x) * 3;
                    frame[o] = shell;
                    frame[o + 1] = shell;
                    frame[o + 2] = shell;
                }
            }
        }

        let mut restorer = TemporalBackgroundRestorer::new(&binary, w, h);
        let mut out = frame.clone();
        restorer.process_frame(&frame, None, &mut out, &alpha, &binary, w, h, 64, 1.0);

        // Deep interior: no local evidence, so it must take the surrounding
        // level rather than the dark ray samples.
        let centre = (32 * w + 32) * 3;
        assert!(
            out[centre] > 150,
            "interior must be pinned to the surrounding level, got {} (ray samples are {shell})",
            out[centre]
        );
        let mut sum = 0u64;
        let mut n = 0u64;
        for y in (my0 + 3)..(my1 - 3) {
            for x in (mx0 + 3)..(mx1 - 3) {
                sum += out[(y * w + x) * 3] as u64;
                n += 1;
            }
        }
        let interior_mean = sum as f64 / n as f64;
        assert!(
            (interior_mean - bg as f64).abs() < 15.0,
            "interior mean {interior_mean:.1} must sit near the background {bg}"
        );

        // Boundary: the correction fades out, so the edge keeps matching its
        // immediate neighbour instead of being dragged into a visible seam.
        let edge = (32 * w + mx0) * 3;
        assert!(
            out[edge] < out[centre],
            "the level correction must fade towards the mask edge: edge {} should stay below the pinned interior {}",
            out[edge],
            out[centre]
        );
    }

    #[test]
    fn temporal_restorer_adapts_in_one_frame_on_a_scene_change() {
        let (w, h) = (24usize, 24usize);
        let mut binary = vec![false; w * h];
        let mut alpha = vec![0u8; w * h];
        for y in 9..15 {
            for x in 9..15 {
                binary[y * w + x] = true;
                alpha[y * w + x] = 255;
            }
        }
        let frame = |value: u8| vec![value; w * h * 3];
        let mut restorer = TemporalBackgroundRestorer::new(&binary, w, h);
        for _ in 0..3 {
            let f = frame(40);
            let mut out = f.clone();
            restorer.process_frame(&f, None, &mut out, &alpha, &binary, w, h, 64, 1.0);
        }
        let bright = frame(180);
        let mut out = bright.clone();
        restorer.process_frame(&bright, None, &mut out, &alpha, &binary, w, h, 64, 1.0);
        let center = (12 * w + 12) * 3;
        assert_eq!(
            out[center], 180,
            "a cut must not leave the repair lagging on the old scene's level"
        );
    }

}
