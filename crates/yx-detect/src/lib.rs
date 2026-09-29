//! Hardware capability probe and performance tiers.
//!
//! Old CPUs stay usable by never editing full 4K sources in the timeline.
//! Export can still target 4K; preview/proxies adapt to the machine.

use serde::{Deserialize, Serialize};

/// How aggressively the editor should protect the host machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PerformanceTier {
    /// Dual-core / no discrete GPU: 540p proxy, 1/8 preview, cheap filters only.
    Potato,
    /// Typical laptop: 720p proxy, 1/4 preview.
    Low,
    /// Decent desktop / modern laptop: 720p or 1080p proxy, 1/2 preview.
    Medium,
    /// Strong CPU + GPU + hardware encode: full or 1/2 preview.
    High,
}

impl PerformanceTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Potato => "potato",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

/// Preview resolution scale relative to the timeline output size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewScale {
    Full,
    Half,
    Quarter,
    Eighth,
}

impl PreviewScale {
    pub fn divisor(self) -> u32 {
        match self {
            Self::Full => 1,
            Self::Half => 2,
            Self::Quarter => 4,
            Self::Eighth => 8,
        }
    }
}

/// Proxy height used while editing (export still reads originals).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyPreset {
    pub height: u32,
    pub video_bitrate_kbps: u32,
}

/// Detected hardware capabilities.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareProfile {
    pub logical_cpus: usize,
    pub physical_cpus: usize,
    pub total_memory_mb: u64,
    /// CPU architecture (`std::env::consts::ARCH`: x86_64, aarch64, ...).
    ///
    /// Recorded so capability decisions that depend on the instruction set
    /// (e.g. whether an AI runtime ships a usable build for this target) can be
    /// explained to the user instead of failing cryptically.
    pub arch: String,
    pub has_discrete_gpu: bool,
    pub hw_decode: Vec<String>,
    pub hw_encode: Vec<String>,
    pub ffmpeg_available: bool,
}

/// Runtime policy derived from [`HardwareProfile`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerformancePolicy {
    pub tier: PerformanceTier,
    pub preview_scale: PreviewScale,
    pub proxy: ProxyPreset,
    /// Soft cap so export does not freeze the UI on old CPUs.
    pub encode_threads: usize,
    /// In preview, only allow cheap filters on potato/low tiers.
    pub preview_allows_heavy_filters: bool,
    pub prefer_hw_decode: bool,
    pub prefer_hw_encode: bool,
}

impl PerformancePolicy {
    pub fn from_profile(profile: &HardwareProfile) -> Self {
        let tier = classify_tier(profile);
        let encode_threads = encode_thread_cap(profile.physical_cpus.max(1));

        let (preview_scale, proxy, preview_allows_heavy_filters) = match tier {
            PerformanceTier::Potato => (
                PreviewScale::Eighth,
                ProxyPreset {
                    height: 540,
                    video_bitrate_kbps: 2500,
                },
                false,
            ),
            PerformanceTier::Low => (
                PreviewScale::Quarter,
                ProxyPreset {
                    height: 720,
                    video_bitrate_kbps: 4000,
                },
                false,
            ),
            PerformanceTier::Medium => (
                PreviewScale::Half,
                ProxyPreset {
                    height: 720,
                    video_bitrate_kbps: 6000,
                },
                true,
            ),
            PerformanceTier::High => (
                PreviewScale::Half,
                ProxyPreset {
                    height: 1080,
                    video_bitrate_kbps: 10000,
                },
                true,
            ),
        };

        Self {
            tier,
            preview_scale,
            proxy,
            encode_threads,
            preview_allows_heavy_filters,
            prefer_hw_decode: !profile.hw_decode.is_empty(),
            prefer_hw_encode: !profile.hw_encode.is_empty(),
        }
    }
}

/// Probe the local machine. Safe to call at app startup.
pub fn probe() -> HardwareProfile {
    let logical = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2);
    // Without a platform-specific physical-core API yet, estimate conservatively.
    let physical = (logical / 2).max(1);

    let total_memory_mb = detect_total_memory_mb();
    let ffmpeg_available = which_ffmpeg().is_some();
    let (hw_decode, hw_encode) = if ffmpeg_available {
        probe_ffmpeg_hwaccels()
    } else {
        (Vec::new(), Vec::new())
    };

    HardwareProfile {
        logical_cpus: logical,
        physical_cpus: physical,
        total_memory_mb,
        arch: std::env::consts::ARCH.to_string(),
        has_discrete_gpu: !hw_encode.is_empty() || !hw_decode.is_empty(),
        hw_decode,
        hw_encode,
        ffmpeg_available,
    }
}

pub fn probe_and_policy() -> (HardwareProfile, PerformancePolicy) {
    let profile = probe();
    let policy = PerformancePolicy::from_profile(&profile);
    (profile, policy)
}

fn classify_tier(profile: &HardwareProfile) -> PerformanceTier {
    let weak_cpu = profile.physical_cpus <= 2;
    let low_ram = profile.total_memory_mb > 0 && profile.total_memory_mb < 6000;
    let strong_cpu = profile.physical_cpus >= 8;
    let has_hw = !profile.hw_encode.is_empty() || !profile.hw_decode.is_empty();

    if weak_cpu || low_ram {
        PerformanceTier::Potato
    } else if profile.physical_cpus <= 4 && !has_hw {
        PerformanceTier::Low
    } else if strong_cpu && has_hw {
        PerformanceTier::High
    } else {
        PerformanceTier::Medium
    }
}

/// Leave one physical core free for the UI / OS.
pub fn encode_thread_cap(physical_cpus: usize) -> usize {
    physical_cpus.saturating_sub(1).max(1)
}

/// Find a binary by checking:
/// 1. Next to the running executable (and its bin/ or resources/ subdirectories)
/// 2. Current working directory (and dev bin folders)
/// 3. System PATH
pub fn find_binary(name: &str) -> Option<std::path::PathBuf> {
    // 1. Check relative to current executable
    if let Ok(current_exe) = std::env::current_exe() {
        if let Some(exe_dir) = current_exe.parent() {
            let candidates = [
                exe_dir.join(name),
                exe_dir.join(format!("{name}.exe")),
                exe_dir.join("bin").join(name),
                exe_dir.join("bin").join(format!("{name}.exe")),
                exe_dir.join("resources").join(name),
                exe_dir.join("resources").join(format!("{name}.exe")),
                exe_dir.join("resources").join("bin").join(name),
                exe_dir
                    .join("resources")
                    .join("bin")
                    .join(format!("{name}.exe")),
            ];
            for candidate in candidates {
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    // 2. Check current working directory
    if let Ok(cwd) = std::env::current_dir() {
        let candidates = [
            cwd.join(name),
            cwd.join(format!("{name}.exe")),
            cwd.join("bin").join(name),
            cwd.join("bin").join(format!("{name}.exe")),
            cwd.join("apps")
                .join("desktop")
                .join("src-tauri")
                .join("bin")
                .join(name),
            cwd.join("apps")
                .join("desktop")
                .join("src-tauri")
                .join("bin")
                .join(format!("{name}.exe")),
        ];
        for candidate in candidates {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    // 3. Fall back to system PATH
    which_bin(name)
}

pub fn ffmpeg_path() -> std::path::PathBuf {
    find_binary("ffmpeg").unwrap_or_else(|| std::path::PathBuf::from("ffmpeg"))
}

pub fn ffprobe_path() -> std::path::PathBuf {
    find_binary("ffprobe").unwrap_or_else(|| std::path::PathBuf::from("ffprobe"))
}

pub fn command_ffmpeg() -> std::process::Command {
    command_no_window(ffmpeg_path())
}

pub fn command_ffprobe() -> std::process::Command {
    command_no_window(ffprobe_path())
}

fn which_ffmpeg() -> Option<std::path::PathBuf> {
    find_binary("ffmpeg")
}

/// Spawn helper that does not flash a console window on Windows.
pub fn command_no_window(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Stdio;
        // CREATE_NO_WINDOW prevents the black ffmpeg console flash on GUI apps.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.stdin(Stdio::null());
    }
    #[cfg(not(windows))]
    {
        use std::process::Stdio;
        cmd.stdin(Stdio::null());
    }
    cmd
}

fn which_bin(name: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let with_exe = dir.join(format!("{name}.exe"));
            if with_exe.is_file() {
                return Some(with_exe);
            }
        }
    }
    None
}

fn detect_total_memory_mb() -> u64 {
    #[cfg(windows)]
    {
        use std::mem::MaybeUninit;
        #[repr(C)]
        struct MemoryStatusEx {
            dw_length: u32,
            dw_memory_load: u32,
            ull_total_phys: u64,
            ull_avail_phys: u64,
            ull_total_page_file: u64,
            ull_avail_page_file: u64,
            ull_total_virtual: u64,
            ull_avail_virtual: u64,
            ull_avail_extended_virtual: u64,
        }

        #[link(name = "kernel32")]
        extern "system" {
            fn GlobalMemoryStatusEx(lpBuffer: *mut MemoryStatusEx) -> i32;
        }

        unsafe {
            let mut status = MaybeUninit::<MemoryStatusEx>::zeroed();
            (*status.as_mut_ptr()).dw_length = std::mem::size_of::<MemoryStatusEx>() as u32;
            if GlobalMemoryStatusEx(status.as_mut_ptr()) != 0 {
                return status.assume_init().ull_total_phys / (1024 * 1024);
            }
        }
    }
    0
}

fn probe_ffmpeg_hwaccels() -> (Vec<String>, Vec<String>) {
    let mut decode = Vec::new();
    let mut encode = Vec::new();

    if let Ok(output) = command_ffmpeg()
        .args(["-hide_banner", "-hwaccels"])
        .output()
    {
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines().skip(1) {
            let name = line.trim().to_ascii_lowercase();
            if name.is_empty() {
                continue;
            }
            // Common hardware decode backends reported by FFmpeg.
            if matches!(
                name.as_str(),
                "cuda" | "qsv" | "d3d11va" | "dxva2" | "vaapi" | "videotoolbox" | "vulkan"
            ) {
                decode.push(name);
            }
        }
    }

    if let Ok(output) = command_ffmpeg()
        .args(["-hide_banner", "-encoders"])
        .output()
    {
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            let lower = line.to_ascii_lowercase();
            for name in [
                "h264_nvenc",
                "hevc_nvenc",
                "h264_qsv",
                "hevc_qsv",
                "h264_amf",
                "hevc_amf",
                "h264_videotoolbox",
                "hevc_videotoolbox",
            ] {
                if lower.contains(name) && !encode.iter().any(|e| e == name) {
                    encode.push(name.to_string());
                }
            }
        }
    }

    (decode, encode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn potato_policy_uses_small_proxy() {
        let profile = HardwareProfile {
            logical_cpus: 4,
            physical_cpus: 2,
            total_memory_mb: 4096,
            arch: "x86_64".into(),
            has_discrete_gpu: false,
            hw_decode: vec![],
            hw_encode: vec![],
            ffmpeg_available: true,
        };
        let policy = PerformancePolicy::from_profile(&profile);
        assert_eq!(policy.tier, PerformanceTier::Potato);
        assert_eq!(policy.proxy.height, 540);
        assert_eq!(policy.preview_scale, PreviewScale::Eighth);
        assert!(!policy.preview_allows_heavy_filters);
        assert_eq!(policy.encode_threads, 1);
    }

    #[test]
    fn encode_cap_leaves_one_core() {
        assert_eq!(encode_thread_cap(8), 7);
        assert_eq!(encode_thread_cap(1), 1);
    }

    #[test]
    fn find_binary_discovers_ffmpeg_or_fallback() {
        let path = ffmpeg_path();
        assert!(!path.as_os_str().is_empty());
        let probe = ffprobe_path();
        assert!(!probe.as_os_str().is_empty());
    }
}
