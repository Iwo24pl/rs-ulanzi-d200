//! CPU / memory / GPU load sampling for the small status window.
//!
//! CPU and memory come from `sysinfo`. GPU load tries NVML first (NVIDIA,
//! cross-platform, enabled by the default `nvidia` feature) and on Linux falls
//! back to reading `gpu_busy_percent` from sysfs for AMD/Intel cards. Other
//! combinations (e.g. AMD/Intel on Windows) report 0.

#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::time::{Duration, Instant};
use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};

#[cfg(feature = "nvidia")]
use nvml_wrapper::Nvml;

/// `sysinfo` computes CPU usage from the delta between two refreshes; it needs
/// roughly `MINIMUM_CPU_UPDATE_INTERVAL` (~200 ms) between them or the result is
/// 0/stale. Skip refreshes that arrive sooner and reuse the last sample.
const MIN_CPU_REFRESH_INTERVAL: Duration = Duration::from_millis(200);

/// Sampler for CPU, memory and GPU utilization percentages.
pub struct SystemMonitor {
    sys: System,
    last_cpu_refresh: Instant,
    cpu_usage: u8,
    #[cfg(feature = "nvidia")]
    nvml: Option<Nvml>,
}

impl SystemMonitor {
    /// Initialise the `sysinfo` handles and (if available) NVML.
    pub fn new() -> Self {
        let mut sys = System::new_with_specifics(
            RefreshKind::nothing()
                .with_cpu(CpuRefreshKind::everything())
                .with_memory(MemoryRefreshKind::everything()),
        );
        sys.refresh_all();

        #[cfg(feature = "nvidia")]
        let nvml = Nvml::init().ok();

        Self {
            sys,
            last_cpu_refresh: Instant::now(),
            cpu_usage: 0,
            #[cfg(feature = "nvidia")]
            nvml,
        }
    }

    /// Returns (CPU usage %, Memory usage %, GPU usage %)
    pub fn get_metrics(&mut self) -> (u8, u8, u8) {
        // The first refresh after construction is unreliable until the minimum
        // interval has elapsed; keep the previous sample (0 initially) then.
        if self.last_cpu_refresh.elapsed() >= MIN_CPU_REFRESH_INTERVAL {
            self.sys.refresh_cpu_usage();
            self.last_cpu_refresh = Instant::now();
            self.cpu_usage = self.sys.global_cpu_usage() as u8;
        }
        self.sys.refresh_memory();

        let cpu_usage = self.cpu_usage;

        let total_mem = self.sys.total_memory();
        let used_mem = self.sys.used_memory();
        let mem_usage = if total_mem > 0 {
            ((used_mem as f64 / total_mem as f64) * 100.0) as u8
        } else {
            0
        };

        let gpu_usage = self.get_gpu_load();

        (cpu_usage, mem_usage, gpu_usage)
    }

    /// Returns the utilisation percentage of the first usable GPU.
    /// Supports NVIDIA (via NVML) and, on Linux, AMD/Intel (via sysfs `gpu_busy_percent`).
    /// On Windows, AMD/Intel GPUs currently report 0 (TODO: PDH/WMI/DXGI).
    fn get_gpu_load(&self) -> u8 {
        // 1) Try NVIDIA GPUs through NVML (cross-platform: nvml.dll on Windows)
        #[cfg(feature = "nvidia")]
        if let Some(nv) = &self.nvml
            && let Ok(device_count) = nv.device_count()
        {
            for i in 0..device_count {
                if let Ok(device) = nv.device_by_index(i)
                    && let Ok(util) = device.utilization_rates()
                {
                    return util.gpu as u8;
                }
            }
        }

        // 2) Fallback (Linux only): scan /sys/class/drm for AMD/Intel cards
        #[cfg(target_os = "linux")]
        {
            let drm_path = Path::new("/sys/class/drm");
            if let Ok(entries) = fs::read_dir(drm_path) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    // Only consider top‑level `cardN` entries
                    if name.starts_with("card") && name.chars().skip(4).all(|c| c.is_ascii_digit())
                    {
                        // Detect vendor via PCI vendor ID
                        let vendor_path = format!("/sys/class/drm/{}/device/vendor", name);
                        if let Ok(vendor) = fs::read_to_string(&vendor_path) {
                            let vendor = vendor.trim();
                            // AMD or Intel → try gpu_busy_percent
                            if vendor == "0x1002" || vendor == "0x8086" {
                                let busy_path =
                                    format!("/sys/class/drm/{}/device/gpu_busy_percent", name);
                                if let Ok(content) = fs::read_to_string(&busy_path)
                                    && let Ok(load) = content.trim().parse::<f32>()
                                {
                                    return load as u8;
                                }
                            }
                        }
                    }
                }
            }
        }

        0
    }
}
