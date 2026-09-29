//! AI object / logo / text removal — backend abstraction and CPU pipeline.
//!
//! # Why this crate exists
//!
//! The editor must never be coupled to one model. Image inpainting is an area
//! that moves fast (LaMa today, video-diffusion models tomorrow), so the
//! editor talks to a [`InpaintingEngine`] trait and nothing else. Swapping or
//! adding a model then touches exactly one file.
//!
//! # Non-negotiables (from the feature brief)
//!
//! * **CPU only.** No CUDA, no TensorRT, no dedicated VRAM. An engine that
//!   needs a GPU must report `EngineAvailability::UnsupportedArch` rather than
//!   fail at run time.
//! * **Offline.** No video, frame, mask or user data ever leaves the machine.
//!   Missing weights produce a clear "AI model not installed" state — never a
//!   silent network fetch.
//! * **ROI, never the full frame.** LaMa on a 4K frame would be unusable on a
//!   low-end CPU. The pipeline crops a padded region around the mask and only
//!   that region is inferred (see [`roi`]).
//! * **Streaming.** Frames are decoded one at a time, processed, composited
//!   and released. The video is never loaded into RAM.
//!
//! # Module map
//!
//! | Module | Role |
//! |---|---|
//! | [`engine`] | the trait + availability + registry |
//! | [`model`] | local model directory, validation, status |
//! | [`policy`] | per-machine AI settings from [`yx_detect`] |
//! | [`roi`] | padded region extraction and re-compositing |
//! | [`job`] | streaming driver: progress, cancel, temporal stability |

pub mod download;
pub mod engine;
pub mod job;
pub mod model;
pub mod policy;
pub mod roi;

// Engine implementations. Private modules: callers reach them through
// `engine_for()` / `resolve_engine()`, so a future engine is added by writing
// one file and touching one match arm — nothing else in the editor changes.
mod builtin;
mod lama;

pub use engine::{
    engine_for, engine_for_with, EngineAvailability, EngineId, InpaintError, InpaintingEngine,
    InputConstraints, RoiRequest, RoiResult,
};
pub use job::{Inpainter, JobStats};
pub use model::{ModelKind, ModelPaths, ModelStatus};
pub use download::{DownloadPhase, DownloadProgress, ModelDownload, run_model_download};
pub use policy::AiSettings;
pub use roi::{Roi, RoiPlan};
