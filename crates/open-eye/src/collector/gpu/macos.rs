//! macOS backend: `ioreg -r -c IOAccelerator` exposes the GPU model, core
//! count and `PerformanceStatistics` (utilization, memory) without root.
//! Apple Silicon GPUs use unified memory, so total memory is system RAM.

#![allow(dead_code)]

use super::collector::{GpuDevice, GpuKind, GpuVendor};
use std::process::Command;
use sysinfo::{MemoryRefreshKind, RefreshKind, System};

pub fn collect() -> Vec<GpuDevice> {
    let Ok(out) = Command::new("ioreg")
        .args(["-r", "-d", "1", "-w0", "-c", "IOAccelerator"])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let total_ram = {
        match System::new_with_specifics(
            RefreshKind::nothing().with_memory(MemoryRefreshKind::everything()),
        ) {
            Ok(sys) => sys.total_memory(),
            Err(_) => 0,
        }
    };
    parse_ioreg(&String::from_utf8_lossy(&out.stdout), total_ram)
}

pub(crate) fn parse_ioreg(text: &str, total_ram: u64) -> Vec<GpuDevice> {
    text.split("+-o ")
        .skip(1)
        .filter_map(|block| {
            let name = string_value(block, "model")?;
            let vendor = vendor_from_name(&name);
            let unified = vendor == GpuVendor::Apple;
            let used = int_value(block, "In use system memory");
            Some(GpuDevice {
                vendor,
                kind: if unified || vendor == GpuVendor::Intel {
                    GpuKind::Integrated
                } else {
                    GpuKind::Unknown
                },
                name,
                utilization_percent: int_value(block, "Device Utilization %").map(|v| v as f32),
                memory_used_in_byte: used,
                memory_total_in_byte: if unified && total_ram > 0 {
                    Some(total_ram)
                } else {
                    None
                },
                core_count: int_value(block, "gpu-core-count").map(|v| v as u32),
                ..GpuDevice::default()
            })
        })
        .collect()
}

fn vendor_from_name(name: &str) -> GpuVendor {
    let n = name.to_ascii_lowercase();
    if n.contains("apple") {
        GpuVendor::Apple
    } else if n.contains("amd") || n.contains("radeon") {
        GpuVendor::Amd
    } else if n.contains("intel") {
        GpuVendor::Intel
    } else if n.contains("nvidia") || n.contains("geforce") {
        GpuVendor::Nvidia
    } else {
        GpuVendor::Other
    }
}

/// Find `"key" = <rest>` or `"key"=<rest>` and return `<rest>`.
fn after_key<'a>(block: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("\"{key}\"");
    let idx = block.find(&pat)? + pat.len();
    block[idx..]
        .trim_start()
        .strip_prefix('=')
        .map(str::trim_start)
}

fn int_value(block: &str, key: &str) -> Option<u64> {
    let rest = after_key(block, key)?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// Handles both `"model" = "Apple M2"` and `"model" = <"Apple M2">`.
fn string_value(block: &str, key: &str) -> Option<String> {
    let rest = after_key(block, key)?.trim_start_matches('<');
    let rest = rest.strip_prefix('"')?;
    Some(rest[..rest.find('"')?].to_string())
}
