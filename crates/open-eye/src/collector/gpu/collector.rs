use crate::collector::DataCreationTime;
use chrono::Utc;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GpuVendor {
    Nvidia,
    Amd,
    Intel,
    Apple,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GpuKind {
    Integrated,
    Discrete,
    Unknown,
}

/// One graphics device. Fields a platform/vendor cannot provide are `None`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuDevice {
    pub vendor: GpuVendor,
    pub kind: GpuKind,
    pub name: String,
    pub pci_bus_id: Option<String>,
    pub driver_version: Option<String>,
    pub utilization_percent: Option<f32>,
    pub memory_total_in_byte: Option<u64>,
    pub memory_used_in_byte: Option<u64>,
    pub temperature_celsius: Option<f32>,
    pub power_usage_watts: Option<f32>,
    pub fan_speed_percent: Option<f32>,
    pub core_clock_mhz: Option<u32>,
    pub memory_clock_mhz: Option<u32>,
    /// CUDA cores (NVIDIA) or GPU cores (Apple).
    pub core_count: Option<u32>,
}

impl Default for GpuDevice {
    fn default() -> Self {
        GpuDevice {
            vendor: GpuVendor::Other,
            kind: GpuKind::Unknown,
            name: String::new(),
            pci_bus_id: None,
            driver_version: None,
            utilization_percent: None,
            memory_total_in_byte: None,
            memory_used_in_byte: None,
            temperature_celsius: None,
            power_usage_watts: None,
            fan_speed_percent: None,
            core_clock_mhz: None,
            memory_clock_mhz: None,
            core_count: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuStats {
    pub gpus: Vec<GpuDevice>,
    pub collected_at: chrono::DateTime<Utc>,
}

impl DataCreationTime for GpuStats {
    fn get_data_creation_time(&self) -> i64 {
        self.collected_at.timestamp()
    }
}

impl GpuStats {
    /// Collects all detectable GPUs. Never panics; returns an empty list
    /// when the machine has no GPU or no readable driver interface.
    pub fn get_current_stats() -> GpuStats {
        let mut gpus = Vec::new();

        #[cfg(target_os = "macos")]
        gpus.extend(super::macos::collect());

        #[cfg(not(target_os = "macos"))]
        {
            let nvidia = super::nvidia::collect();
            let nvml_worked = !nvidia.is_empty();
            gpus.extend(nvidia);

            #[cfg(target_os = "linux")]
            // AMD + Intel (incl. integrated); NVIDIA only if NVML found nothing.
            gpus.extend(super::linux_drm::collect(!nvml_worked));
            #[cfg(not(target_os = "linux"))]
            let _ = nvml_worked;
        }

        GpuStats {
            gpus,
            collected_at: Utc::now(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::gpu::{linux_drm, macos};

    #[test]
    fn get_current_gpu_stats_test() {
        let res = GpuStats::get_current_stats();
        println!("{:#?}", res);
        for g in &res.gpus {
            assert!(!g.name.is_empty(), "gpu name should not be empty");
            if let Some(u) = g.utilization_percent {
                assert!((0.0..=100.0).contains(&u), "utilization out of range: {u}");
            }
            if let (Some(total), Some(used)) = (g.memory_total_in_byte, g.memory_used_in_byte) {
                assert!(used <= total, "used memory {used} > total {total}");
            }
        }
    }

    #[test]
    fn parse_dpm_table() {
        let t = "0: 300Mhz\n1: 1200Mhz *\n2: 2400Mhz\n";
        assert_eq!(linux_drm::parse_active_dpm_mhz(t), Some(1200));
        assert_eq!(linux_drm::parse_active_dpm_mhz("0: 300Mhz\n"), None);
    }

    #[test]
    fn parse_lspci() {
        let l = r#"00:02.0 "VGA compatible controller" "Intel Corporation" "UHD Graphics 630" -r02 "Dell" "0801""#;
        assert_eq!(
            linux_drm::parse_lspci_mm(l).as_deref(),
            Some("Intel Corporation UHD Graphics 630")
        );
    }

    #[test]
    fn parse_ioreg_apple_silicon() {
        let out = r#"+-o AGXAcceleratorG14X  <class AGXAcceleratorG14X, id 0x1, registered>
    {
      "model" = "Apple M2 Pro"
      "gpu-core-count" = 19
      "PerformanceStatistics" = {"In use system memory"=1073741824,"Device Utilization %"=37,"Alloc system memory"=2147483648}
    }
"#;
        let gpus = macos::parse_ioreg(out, 16 * 1024 * 1024 * 1024);
        assert_eq!(gpus.len(), 1);
        let g = &gpus[0];
        assert_eq!(g.vendor, GpuVendor::Apple);
        assert_eq!(g.kind, GpuKind::Integrated);
        assert_eq!(g.name, "Apple M2 Pro");
        assert_eq!(g.utilization_percent, Some(37.0));
        assert_eq!(g.core_count, Some(19));
        assert_eq!(g.memory_used_in_byte, Some(1073741824));
        assert_eq!(g.memory_total_in_byte, Some(16 * 1024 * 1024 * 1024));
    }
}
