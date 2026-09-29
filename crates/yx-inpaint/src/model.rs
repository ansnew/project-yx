//! Local model discovery and validation.
//!
//! # Rules this module enforces
//!
//! * Weights are never downloaded. If they are absent the caller gets
//!   [`ModelStatus::Missing`] and surfaces "AI model not installed".
//! * A corrupt or wrong file is reported as [`ModelStatus::Invalid`] — it must
//!   never crash the editor or poison the rest of the session.
//! * Paths follow the existing project convention:
//!   `%LOCALAPPDATA%/ProjectYX/models/...` (`$HOME/ProjectYX` on Linux),
//!   mirroring `dirs_data()` in the desktop crate.
//!
//! # Why weights are not bundled
//!
//! A LaMa ONNX export is tens to hundreds of MB, and its licence is separate
//! from this project's. Bundling it would commit the repo to a
//! redistribution decision that is not ours to make. Instead the app ships a
//! clear local path plus a setup script (see `models/README.md`).

use std::path::{Path, PathBuf};

/// Supported model families.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelKind {
    /// LaMa — resolution-robust large-mask inpainting.
    Lama,
}

impl ModelKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lama => "lama",
        }
    }

    /// Default filename inside the kind's directory.
    pub fn file_name(self) -> &'static str {
        match self {
            Self::Lama => "lama.onnx",
        }
    }
}

/// Resolved model locations under one root.
#[derive(Debug, Clone)]
pub struct ModelPaths {
    root: PathBuf,
}

impl ModelPaths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The conventional root, matching the desktop crate's `dirs_data()`.
    pub fn default_root() -> PathBuf {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("ProjectYX").join("models")
    }

    pub fn from_default_root() -> Self {
        Self::new(Self::default_root())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn dir(&self, kind: ModelKind) -> PathBuf {
        self.root.join(kind.as_str())
    }

    pub fn file(&self, kind: ModelKind) -> PathBuf {
        self.dir(kind).join(kind.file_name())
    }
}

/// Outcome of looking for a model on disk.
#[derive(Debug, Clone)]
pub enum ModelStatus {
    /// Present and passes validation.
    Ready { path: PathBuf, bytes: u64 },
    /// File not found. This is the normal state on a fresh install.
    Missing { path: PathBuf },
    /// Present but unusable (wrong size, unreadable, checksum mismatch).
    Invalid { path: PathBuf, reason: String },
}

impl ModelStatus {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }

    pub fn path(&self) -> &Path {
        match self {
            Self::Ready { path, .. } | Self::Missing { path } | Self::Invalid { path, .. } => path,
        }
    }

    /// User-facing explanation. `None` when ready.
    pub fn message(&self) -> Option<String> {
        match self {
            Self::Ready { .. } => None,
            Self::Missing { path } => Some(format!(
                "AI model not installed. Expected: {}. {}",
                path.display(),
                SETUP_HINT
            )),
            Self::Invalid { path, reason } => Some(format!(
                "AI model is unusable ({}): {}. {}",
                reason,
                path.display(),
                SETUP_HINT
            )),
        }
    }
}

/// Shown whenever a model is missing or broken, so the user always knows the
/// next step instead of staring at a dead button.
pub const SETUP_HINT: &str = "Run scripts/fetch-lama-model.ps1 (or .sh) once, or place a LaMa ONNX export there manually. The editor never downloads models automatically.";

/// A real model is at least this big; anything smaller is a stub or an HTML
/// error page saved as a file.
const MIN_BYTES: u64 = 1 << 20; // 1 MiB
/// Sanity ceiling. Not a hard limit on legitimate models, just a guard against
/// a nonsense file being treated as weights.
const MAX_BYTES: u64 = 3u64 << 30; // 3 GiB

/// Locate and validate the LaMa model at the conventional path.
pub fn status(kind: ModelKind) -> ModelStatus {
    status_at(&ModelPaths::from_default_root(), kind)
}

/// Same as [`status`] but against an explicit root (used by tests and by the
/// desktop crate, which already knows its data dir).
pub fn status_at(paths: &ModelPaths, kind: ModelKind) -> ModelStatus {
    let path = paths.file(kind);
    match validate(&path) {
        Ok(bytes) => ModelStatus::Ready { path, bytes },
        Err(reason) if is_not_found(&reason) => ModelStatus::Missing { path },
        Err(reason) => ModelStatus::Invalid { path, reason },
    }
}

/// Validate a candidate model file. Returns its size on success.
pub fn validate(path: &Path) -> Result<u64, String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a regular file".to_string());
    }
    let bytes = meta.len();
    if bytes < MIN_BYTES {
        return Err(format!(
            "file is only {bytes} bytes — too small to be a model"
        ));
    }
    if bytes > MAX_BYTES {
        return Err(format!("file is {bytes} bytes — implausibly large"));
    }
    // Optional integrity check: if the user (or the fetch script) dropped a
    // `*.sha256` next to the model, honour it. We cannot know the hash of
    // whatever weights the user chose, so this is opt-in by design — a missing
    // sidecar is not an error.
    if let Some(expected) = read_expected_sha256(path) {
        let actual = sha256_of(path)?;
        if !actual.eq_ignore_ascii_case(&expected) {
            return Err(format!(
                "checksum mismatch (expected {expected}, got {actual})"
            ));
        }
    }
    Ok(bytes)
}

fn is_not_found(reason: &str) -> bool {
    // Treat "the file simply isn't there yet" as missing, not broken. This has
    // to cover both OS wordings:
    //   * Windows, file absent:            "No such file or directory (os error 2)"  (rare)
    //   * Windows, PARENT DIR absent:      "The system cannot find the path specified. (os error 3)"
    //   * Unix:                            "No such file or directory (os error 2)"
    // os error 3 is the common case on a fresh install (nothing has created the
    // `models/lama/` directory yet), so omitting it made a first-run model look
    // permanently broken instead of merely absent.
    let r = reason.to_ascii_lowercase();
    r.contains("no such file")
        || r.contains("not found")
        || r.contains("cannot find the path")
        || r.contains("could not find")
        || r.contains("os error 2")
        || r.contains("os error 3")
}

fn sha256_of(path: &Path) -> Result<String, String> {
    // Small dependency-free SHA-256: the model check is a one-off, not a hot
    // path, and pulling in a crypto crate for it would be disproportionate.
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    Ok(sha256_hex(&data))
}

fn read_expected_sha256(model: &Path) -> Option<String> {
    let sidecar = model.with_extension("sha256");
    let text = std::fs::read_to_string(sidecar).ok()?;
    let first = text.split_whitespace().next()?.to_string();
    if first.len() >= 64 {
        Some(first)
    } else {
        None
    }
}

/// Minimal SHA-256 (FIPS 180-4), used only for the optional model checksum.
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, slot) in w.iter_mut().enumerate().take(16) {
            let b = &chunk[i * 4..i * 4 + 4];
            *slot = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    h.iter().map(|v| format!("{v:08x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// The model destination is a hard contract: the downloader writes here,
    /// `status()` reads here, and the desktop short-circuit that prevents a
    /// re-download depends on both agreeing. If these ever drift, the "it says
    /// installed but downloads every time" bug comes straight back.
    #[test]
    fn model_file_lands_where_status_looks() {
        let paths = ModelPaths::new(std::env::temp_dir().join("yx-model-contract"));
        let expected = paths.root().join("lama").join("lama.onnx");
        assert_eq!(paths.file(ModelKind::Lama), expected);
        assert_eq!(paths.dir(ModelKind::Lama), paths.root().join("lama"));
    }

    /// Default root must match the desktop crate's data dir exactly.
    #[test]
    fn default_root_is_the_project_data_dir() {
        let root = ModelPaths::default_root();
        assert!(
            root.ends_with(Path::new("ProjectYX").join("models")),
            "got {root:?}"
        );
        assert!(root.is_absolute() || std::env::var_os("LOCALAPPDATA").is_none());
    }

    /// A missing file is `Missing`, never `Invalid` — the UI branches on this
    /// to decide between "Install" and "installed but broken", so conflating
    /// them would show a repair message for a fresh install.
    #[test]
    fn absent_file_reports_missing_not_invalid() {
        let paths = ModelPaths::new(std::env::temp_dir().join("yx-model-absent-xyz"));
        let st = status_at(&paths, ModelKind::Lama);
        assert!(matches!(st, ModelStatus::Missing { .. }), "got {st:?}");
        assert!(!st.is_ready());
        assert!(st.message().is_some());
    }

    /// A too-small file must be rejected. This is the guard that stops a saved
    /// HTML error page (or a truncated `.part` left behind by a dead transfer)
    /// from being treated as installed weights — the second half of the user's
    /// "it says installed but doesn't work" report.
    #[test]
    fn truncated_file_is_rejected_and_never_ready() {
        let root = std::env::temp_dir().join(format!("yx-model-small-{}", std::process::id()));
        let paths = ModelPaths::new(&root);
        let file = paths.file(ModelKind::Lama);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        {
            let mut f = std::fs::File::create(&file).unwrap();
            f.write_all(b"<html>404 not found</html>").unwrap();
        }
        let st = status_at(&paths, ModelKind::Lama);
        assert!(!st.is_ready(), "a 25-byte stub must not be ready");
        assert!(matches!(st, ModelStatus::Invalid { .. }), "got {st:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// And a file above the minimum size does become `Ready` — proving the
    /// short-circuit has a real positive path, not just a negative one.
    #[test]
    fn plausible_file_is_ready() {
        let root = std::env::temp_dir().join(format!("yx-model-ok-{}", std::process::id()));
        let paths = ModelPaths::new(&root);
        let file = paths.file(ModelKind::Lama);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, vec![0u8; (MIN_BYTES + 1) as usize]).unwrap();
        let st = status_at(&paths, ModelKind::Lama);
        assert!(st.is_ready(), "got {st:?}");
        assert!(st.message().is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
