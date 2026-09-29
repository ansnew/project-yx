//! Per-machine AI settings.
//!
//! Derived from the **already existing** [`yx_detect::PerformanceTier`] rather
//! than a second hardware probe — one detector, one source of truth. A machine
//! that is already classified `Potato` for previews must not suddenly be asked
//! to run 512² neural inference on four worker threads.
//!
//! The numbers below are deliberately conservative. They are *safe starting
//! points*, not benchmarked optima — the brief explicitly forbids claiming
//! exact performance numbers.

use yx_detect::{HardwareProfile, PerformanceTier};

/// Everything the pipeline needs to know about how hard it may push.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AiSettings {
    /// Longest edge fed to the model. ROIs larger than this are downscaled
    /// before inference and the result is upscaled on composite.
    pub max_roi_edge: u32,
    /// How many ROI inferences may run concurrently.
    pub workers: usize,
    /// Pixels of context kept around the mask when building the ROI. More
    /// context helps the model, but costs inference time quadratically.
    pub roi_padding_px: u32,
    /// Whether a static mask may reuse the previous frame's reconstruction.
    /// This is the main defence against flicker on a static watermark.
    pub temporal_reuse: bool,
    /// Whether the reconstruction's brightness is matched to the untouched
    /// pixels surrounding the hole. See `job::match_tone_to_ring`: LaMa is an
    /// image model and does not know the frame's local level, so it returns
    /// fills that are measurably off (9 levels on the reference clip) and read
    /// as a visible patch. Matched by default; per-frame byte counters only.
    pub tone_match: bool,
    /// Skip inference entirely on frames where the mask covers nothing.
    pub skip_empty_frames: bool,
}

impl Default for AiSettings {
    fn default() -> Self {
        Self::for_tier(PerformanceTier::Medium, None)
    }
}

impl AiSettings {
    /// Settings for a tier, optionally refined by the concrete profile.
    pub fn for_tier(tier: PerformanceTier, profile: Option<&HardwareProfile>) -> Self {
        let base = match tier {
            // Dual-core / <6 GB: infer tiny, one at a time, minimum padding.
            PerformanceTier::Potato => Self {
                max_roi_edge: 256,
                workers: 1,
                roi_padding_px: 24,
                temporal_reuse: true,
                tone_match: true,
                skip_empty_frames: true,
            },
            PerformanceTier::Low => Self {
                max_roi_edge: 320,
                workers: 2,
                roi_padding_px: 32,
                temporal_reuse: true,
                tone_match: true,
                skip_empty_frames: true,
            },
            PerformanceTier::Medium => Self {
                max_roi_edge: 512,
                workers: 3,
                roi_padding_px: 48,
                temporal_reuse: true,
                tone_match: true,
                skip_empty_frames: true,
            },
            PerformanceTier::High => Self {
                max_roi_edge: 512,
                workers: 4,
                roi_padding_px: 64,
                temporal_reuse: true,
                tone_match: true,
                skip_empty_frames: true,
            },
        };
        base.clamped_to(profile)
    }

    /// Apply absolute guards that a tier alone cannot express.
    ///
    /// Tier says "High", but a High-classified machine can still be
    /// memory-starved (or a tiny core count) in edge cases. These clamps are
    /// what make "do not create excessive threads on low-core CPUs" true in
    /// practice rather than in comment only.
    pub fn clamped_to(self, profile: Option<&HardwareProfile>) -> Self {
        let Some(p) = profile else {
            return self;
        };
        let mut s = self;

        // Leave at least one core for the UI and the decoder, and never
        // promise more workers than the machine plausibly has.
        let cpu_ceiling = p.physical_cpus.saturating_sub(1).max(1);
        s.workers = s.workers.min(cpu_ceiling);

        // RAM guards: a model plus several in-flight ROIs is a real allocation.
        // Under ~4 GB, parallelism is a liability, not a speedup.
        if p.total_memory_mb > 0 && p.total_memory_mb < 4096 {
            s.workers = 1;
            s.max_roi_edge = s.max_roi_edge.min(320);
        }

        s
    }

    /// From a freshly probed profile (what the desktop crate calls at startup).
    pub fn probe() -> Self {
        let (profile, policy) = yx_detect::probe_and_policy();
        Self::for_tier(policy.tier, Some(&profile))
    }

    /// Short human summary for the UI / logs.
    pub fn describe(&self) -> String {
        format!(
            "roi<= {}px, {} worker{}, {}px padding{}",
            self.max_roi_edge,
            self.workers,
            if self.workers == 1 { "" } else { "s" },
            self.roi_padding_px,
            if self.temporal_reuse {
                ", temporal reuse on"
            } else {
                ""
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(cpus: usize, ram_mb: u64) -> HardwareProfile {
        HardwareProfile {
            logical_cpus: cpus * 2,
            physical_cpus: cpus,
            total_memory_mb: ram_mb,
            has_discrete_gpu: false,
            hw_decode: vec![],
            hw_encode: vec![],
            ffmpeg_available: true,
            arch: std::env::consts::ARCH.to_string(),
        }
    }

    /// A dual-core machine must never be handed more than one worker, however
    /// generous its tier looks.
    #[test]
    fn low_core_machines_get_one_worker() {
        let s = AiSettings::for_tier(PerformanceTier::High, Some(&profile(2, 16384)));
        assert_eq!(s.workers, 1, "2 physical cores must clamp to 1 worker");
    }

    /// Low RAM forces serial work and a smaller inference size regardless of
    /// tier — parallelism on a memory-starved box causes swapping, not speed.
    #[test]
    fn low_ram_forces_serial_and_smaller_roi() {
        let s = AiSettings::for_tier(PerformanceTier::High, Some(&profile(16, 2048)));
        assert_eq!(s.workers, 1);
        assert!(s.max_roi_edge <= 320, "got {}", s.max_roi_edge);
    }

    /// A capable machine gets the full budget.
    #[test]
    fn strong_machine_uses_the_budget() {
        let s = AiSettings::for_tier(PerformanceTier::High, Some(&profile(8, 32768)));
        assert!(s.workers >= 2, "got {}", s.workers);
        assert_eq!(s.max_roi_edge, 512);
    }

    /// Tiers are monotonic in inference size — a weaker machine never infers
    /// at a larger resolution than a stronger one.
    #[test]
    fn tier_is_monotonic_in_roi_size() {
        let p = None;
        let potato = AiSettings::for_tier(PerformanceTier::Potato, p).max_roi_edge;
        let low = AiSettings::for_tier(PerformanceTier::Low, p).max_roi_edge;
        let medium = AiSettings::for_tier(PerformanceTier::Medium, p).max_roi_edge;
        let high = AiSettings::for_tier(PerformanceTier::High, p).max_roi_edge;
        assert!(potato <= low && low <= medium && medium <= high);
    }

    /// Every tier must keep at least one worker; zero would deadlock the job.
    #[test]
    fn never_zero_workers() {
        for tier in [
            PerformanceTier::Potato,
            PerformanceTier::Low,
            PerformanceTier::Medium,
            PerformanceTier::High,
        ] {
            for cpus in [1usize, 2, 4, 8] {
                let s = AiSettings::for_tier(tier, Some(&profile(cpus, 8192)));
                assert!(s.workers >= 1, "{tier:?}@{cpus} gave {}", s.workers);
            }
        }
    }
}
