//! NVIDIA backend via NVML (`libnvidia-ml`), loaded at runtime.
//! If the driver is not installed, `Nvml::init()` fails and we report no devices.

#![allow(dead_code)]

use super::collector::{GpuDevice, GpuKind, GpuVendor};
use nvml_wrapper::enum_wrappers::device::{Clock, TemperatureSensor};
use nvml_wrapper::Nvml;

pub fn collect() -> Vec<GpuDevice> {
    let Ok(nvml) = Nvml::init() else {
        return Vec::new();
    };
    let driver_version = nvml.sys_driver_version().ok();
    let count = nvml.device_count().unwrap_or(0);

    let mut devices = Vec::new();
    for i in 0..count {
        let Ok(dev) = nvml.device_by_index(i) else {
            continue;
        };
        let memory = dev.memory_info().ok();
        devices.push(GpuDevice {
            vendor: GpuVendor::Nvidia,
            kind: GpuKind::Discrete,
            name: dev.name().unwrap_or_else(|_| "NVIDIA GPU".to_string()),
            pci_bus_id: dev.pci_info().ok().map(|p| p.bus_id),
            driver_version: driver_version.clone(),
            utilization_percent: dev.utilization_rates().ok().map(|u| u.gpu as f32),
            memory_total_in_byte: memory.as_ref().map(|m| m.total),
            memory_used_in_byte: memory.as_ref().map(|m| m.used),
            temperature_celsius: dev
                .temperature(TemperatureSensor::Gpu)
                .ok()
                .map(|t| t as f32),
            power_usage_watts: dev.power_usage().ok().map(|mw| mw as f32 / 1000.0),
            fan_speed_percent: dev.fan_speed(0).ok().map(|f| f as f32),
            core_clock_mhz: dev.clock_info(Clock::Graphics).ok(),
            memory_clock_mhz: dev.clock_info(Clock::Memory).ok(),
            core_count: dev.num_cores().ok(),
        });
    }
    devices
}
