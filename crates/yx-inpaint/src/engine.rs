//! The engine abstraction the editor is allowed to depend on.
//!
//! Nothing in the UI, timeline or export may name a specific model. They ask
//! for an [`EngineId`] and talk to [`InpaintingEngine`].

use std::fmt;

/// Which backend performs the reconstruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineId {
    /// LaMa (Fourier-convolution inpainting) running on CPU via ONNX Runtime.
    Lama,
    /// Built-in non-neural reconstruction (diffusion from surrounding pixels).
    /// Always available: no model, no download, no extra runtime. Weaker on
    /// structured backgrounds, but it means the feature still produces a result
    /// on a machine without LaMa installed.
    BuiltInCpu,
}

impl EngineId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lama => "lama",
            Self::BuiltInCpu => "builtin_cpu",
        }
    }

    /// The engine to use when nothing is specified.
    pub fn default_id() -> Self {
        // The built-in engine is always available, so defaulting to it means a
        // fresh install produces output immediately. LaMa is opt-in and only
        // used once its weights are present.
        Self::BuiltInCpu
    }

    /// Parse from an effect param. Unknown values yield `None` so the caller
    /// can fall back rather than silently doing the wrong thing.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "lama" | "lama_cpu" | "ai" => Some(Self::Lama),
            "builtin" | "builtin_cpu" | "cpu" | "fallback" | "classic" => Some(Self::BuiltInCpu),
            _ => None,
        }
    }
}

impl fmt::Display for EngineId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether an engine can actually run *right now* on this machine.
///
/// Deliberately a separate, CHEAP query from inference: the UI needs to show
/// "AI model not installed" without loading 200 MB of weights. Loading happens
/// lazily on the first [`InpaintingEngine::inpaint_roi`] call.
#[derive(Debug, Clone)]
pub enum EngineAvailability {
    /// Ready to run.
    Ready,
    /// Weights are absent or corrupt. `hint` tells the user what to do.
    MissingModel { path: String, hint: String },
    /// The runtime itself is unavailable (e.g. built without the `lama`
    /// feature, or ONNX Runtime failed to initialise).
    RuntimeUnavailable { detail: String },
    /// This CPU/OS cannot run the engine (e.g. no supported instruction set).
    UnsupportedArch { detail: String },
}

impl EngineAvailability {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }

    /// User-facing status line. The brief requires a clear
    /// "AI model not installed" style message instead of a silent attempt to
    /// fetch anything.
    pub fn message(&self) -> Option<String> {
        match self {
            Self::Ready => None,
            Self::MissingModel { path, hint } => Some(format!(
                "AI model not installed. Expected model at: {path}. {hint}"
            )),
            Self::RuntimeUnavailable { detail } => {
                Some(format!("AI runtime unavailable: {detail}"))
            }
            Self::UnsupportedArch { detail } => {
                Some(format!("AI engine unsupported on this system: {detail}"))
            }
        }
    }
}

/// What the model wants its input to look like.
///
/// The pipeline uses these to decide how far a ROI may be downscaled before
/// inference, and whether it must be padded to a multiple.
#[derive(Debug, Clone, Copy)]
pub struct InputConstraints {
    /// Longest edge the model handles well. Larger ROIs are downscaled to this
    /// before inference and the result is upscaled on composite.
    pub max_edge: u32,
    /// Inference input dimensions must be a multiple of this (1 = any size).
    pub align: u32,
    /// Roughly the resolution the model was trained at, used as a floor so a
    /// tiny ROI is not upscaled into mush.
    pub native_size: u32,
}

impl Default for InputConstraints {
    fn default() -> Self {
        Self {
            max_edge: 512,
            align: 8,
            native_size: 256,
        }
    }
}

/// One region handed to an engine.
///
/// `rgb` is tightly packed RGB24 (`width * height * 3`). `mask` is a single
/// channel, `width * height`, where **255 means "remove this pixel"** and 0
/// means "keep". Only the ROI is passed — never a whole frame.
#[derive(Debug, Clone, Copy)]
pub struct RoiRequest<'a> {
    pub rgb: &'a [u8],
    pub mask: &'a [u8],
    pub width: u32,
    pub height: u32,
}

/// A reconstructed region, same geometry as the request.
#[derive(Debug, Clone)]
pub struct RoiResult {
    pub rgb: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// Everything that can go wrong in a single inference call.
///
/// Every variant is recoverable: the caller reports it and leaves the frame
/// untouched. A failed inference must never abort the whole render or crash
/// the editor (see the brief's error-handling list).
#[derive(Debug, Clone)]
pub enum InpaintError {
    /// Engine cannot run (model missing, runtime absent, unsupported CPU).
    NotAvailable(String),
    /// Geometry or buffer sizes do not line up.
    InvalidInput(String),
    /// The model ran but produced a failure.
    Inference(String),
    /// The job was cancelled; caller unwinds and cleans up.
    Cancelled,
}

impl fmt::Display for InpaintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAvailable(s) => write!(f, "engine unavailable: {s}"),
            Self::InvalidInput(s) => write!(f, "invalid input: {s}"),
            Self::Inference(s) => write!(f, "inference failed: {s}"),
            Self::Cancelled => f.write_str("cancelled"),
        }
    }
}

impl std::error::Error for InpaintError {}

/// A pluggable inpainting backend.
///
/// Implementations must be `Send + Sync` because the streaming job drives them
/// from a worker thread while the UI stays responsive. They should hold the
/// loaded model across calls — loading per frame would dominate runtime.
pub trait InpaintingEngine: Send + Sync {
    fn id(&self) -> EngineId;

    fn display_name(&self) -> &'static str;

    /// Cheap readiness check. Must not load the model.
    fn availability(&self) -> EngineAvailability;

    fn input_constraints(&self) -> InputConstraints;

    /// Reconstruct the masked pixels of one ROI.
    ///
    /// Called once per frame (or per changed frame for static masks), so it
    /// must not allocate the model or scratch buffers per call.
    fn inpaint_roi(&self, req: RoiRequest<'_>) -> Result<RoiResult, InpaintError>;
}

/// Build the engine for an id, configured for this machine. Cheap: does not
/// load weights.
pub fn engine_for_with(id: EngineId, settings: &crate::policy::AiSettings) -> Box<dyn InpaintingEngine> {
    match id {
        EngineId::Lama => Box::new(crate::lama::LamaCpuEngine::with_threads(settings.workers)),
        EngineId::BuiltInCpu => Box::new(crate::builtin::BuiltInCpuEngine::new()),
    }
}

/// Build the engine for an id with default settings. Cheap: does not load
/// weights. Prefer [`engine_for_with`] when the real machine budget is known.
pub fn engine_for(id: EngineId) -> Box<dyn InpaintingEngine> {
    engine_for_with(id, &crate::policy::AiSettings::default())
}

/// Pick a usable engine, preferring `preferred`.
///
/// If the preferred engine is unavailable this degrades to the fallback and
/// returns it, so a machine without the model still produces a result. The
/// caller surfaces `notice` to the user so the degradation is never silent.
pub fn resolve_engine(preferred: EngineId) -> (Box<dyn InpaintingEngine>, Option<String>) {
    let engine = engine_for(preferred);
    match engine.availability() {
        EngineAvailability::Ready => (engine, None),
        unavailable => {
            let notice = unavailable.message().unwrap_or_default();
            if preferred == EngineId::BuiltInCpu {
                return (engine, Some(notice));
            }
            let fb = engine_for(EngineId::BuiltInCpu);
            match fb.availability() {
                EngineAvailability::Ready => (
                    fb,
                    Some(format!(
                        "{notice} Using the built-in (non-AI) remover instead."
                    )),
                ),
                other => (fb, Some(other.message().unwrap_or(notice))),
            }
        }
    }
}
