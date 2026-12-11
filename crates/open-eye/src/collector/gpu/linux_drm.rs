//! AMD and Intel (plus NVIDIA fallback without NVML) backend using
//! `/sys/class/drm`. Works for discrete cards and integrated graphics.
//!
//! Intel has no utilization counter in sysfs (it needs perf / intel_gpu_top),
//! so Intel devices report name, clock, temperature and power where available.

#![allow(dead_code)]

use super::collector::{GpuDevice, GpuKind, GpuVendor};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const DRM_ROOT: &str = "/sys/class/drm";
const GIB: u64 = 1024 * 1024 * 1024;

pub fn collect(include_nvidia: bool) -> Vec<GpuDevice> {
    let Ok(entries) = fs::read_dir(DRM_ROOT) else {
        return Vec::new();
    };
    let mut cards: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| is_card_dir(p))
        .collect();
    cards.sort();

    cards
        .iter()
        .filter_map(|card| read_card(card, include_nvidia))
        .collect()
}

/// `card0`, `card1`, ... but not `card0-HDMI-A-1` or `renderD128`.
fn is_card_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix("card"))
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
}

fn read_card(card: &Path, include_nvidia: bool) -> Option<GpuDevice> {
    let dev = card.join("device");
    let vendor_id = read_hex(&dev.join("vendor"))?;
    let vendor = match vendor_id {
        0x1002 => GpuVendor::Amd,
        0x8086 => GpuVendor::Intel,
        0x10de if include_nvidia => GpuVendor::Nvidia,
        0x10de => return None,
        _ => GpuVendor::Other,
    };
    let device_id = read_hex(&dev.join("device")).unwrap_or(0);
    let slot = pci_slot(&dev);
    let hwmon = first_hwmon(&dev);

    let mut gpu = GpuDevice {
        vendor,
        name: slot
            .as_deref()
            .and_then(lspci_name)
            .unwrap_or_else(|| fallback_name(vendor, vendor_id, device_id)),
        pci_bus_id: slot.clone(),
        driver_version: read_driver(&dev),
        ..GpuDevice::default()
    };

    if let Some(hw) = &hwmon {
        gpu.temperature_celsius = read_u64(&hw.join("temp1_input")).map(|t| t as f32 / 1000.0);
        gpu.power_usage_watts = read_u64(&hw.join("power1_average"))
            .or_else(|| read_u64(&hw.join("power1_input")))
            .map(|uw| uw as f32 / 1_000_000.0);
        gpu.fan_speed_percent = match (read_u64(&hw.join("pwm1")), read_u64(&hw.join("pwm1_max"))) {
            (Some(v), Some(max)) if max > 0 => Some(v as f32 * 100.0 / max as f32),
            (Some(v), None) => Some(v as f32 * 100.0 / 255.0),
            _ => None,
        };
    }

    match vendor {
        GpuVendor::Amd => {
            gpu.utilization_percent = read_u64(&dev.join("gpu_busy_percent")).map(|v| v as f32);
            gpu.memory_total_in_byte = read_u64(&dev.join("mem_info_vram_total"));
            gpu.memory_used_in_byte = read_u64(&dev.join("mem_info_vram_used"));
            gpu.core_clock_mhz = fs::read_to_string(dev.join("pp_dpm_sclk"))
                .ok()
                .and_then(|s| parse_active_dpm_mhz(&s));
            gpu.memory_clock_mhz = fs::read_to_string(dev.join("pp_dpm_mclk"))
                .ok()
                .and_then(|s| parse_active_dpm_mhz(&s));
            // APUs only expose a small VRAM carve-out; real dGPUs have far more.
            gpu.kind = match gpu.memory_total_in_byte {
                Some(total) if total < 2 * GIB => GpuKind::Integrated,
                Some(_) => GpuKind::Discrete,
                None => GpuKind::Unknown,
            };
        }
        GpuVendor::Intel => {
            gpu.core_clock_mhz = read_u64(&card.join("gt_cur_freq_mhz"))
                .or_else(|| read_u64(&dev.join("tile0/gt0/freq0/cur_freq")))
                .map(|v| v as u32);
            // Integrated Intel GPUs sit on PCI bus 00; Arc cards sit behind a bridge.
            gpu.kind = match slot.as_deref().map(|s| s.split(':').nth(1)) {
                Some(Some("00")) => GpuKind::Integrated,
                Some(_) => GpuKind::Discrete,
                None => GpuKind::Unknown,
            };
        }
        _ => {}
    }
    Some(gpu)
}

/// Pick the clock marked active (`*`) from a `pp_dpm_*` table:
/// `0: 300Mhz\n1: 1200Mhz *\n`.
pub(crate) fn parse_active_dpm_mhz(table: &str) -> Option<u32> {
    let line = table.lines().find(|l| l.trim_end().ends_with('*'))?;
    let after_colon = line.split(':').nth(1)?.trim();
    let digits: String = after_colon
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// Parse `lspci -mm -s <slot>` into "<vendor> <device>".
pub(crate) fn parse_lspci_mm(line: &str) -> Option<String> {
    let fields: Vec<&str> = line.split('"').skip(1).step_by(2).collect();
    // fields: class, vendor, device, ...
    let vendor = fields.get(1)?.trim();
    let device = fields.get(2)?.trim();
    if device.is_empty() {
        return None;
    }
    Some(format!("{vendor} {device}"))
}

fn lspci_name(slot: &str) -> Option<String> {
    let out = Command::new("lspci")
        .args(["-mm", "-s", slot])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_lspci_mm(String::from_utf8_lossy(&out.stdout).lines().next()?)
}

fn fallback_name(vendor: GpuVendor, vendor_id: u64, device_id: u64) -> String {
    format!("{vendor:?} GPU [{vendor_id:04x}:{device_id:04x}]")
}

fn pci_slot(dev: &Path) -> Option<String> {
    let uevent = fs::read_to_string(dev.join("uevent")).ok()?;
    uevent
        .lines()
        .find_map(|l| l.strip_prefix("PCI_SLOT_NAME="))
        .map(|s| s.trim().to_string())
}

fn read_driver(dev: &Path) -> Option<String> {
    fs::read_link(dev.join("driver"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
}

fn first_hwmon(dev: &Path) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(dev.join("hwmon"))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .collect();
    dirs.sort();
    dirs.into_iter().next()
}

fn read_u64(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn read_hex(path: &Path) -> Option<u64> {
    let s = fs::read_to_string(path).ok()?;
    u64::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok()
}
