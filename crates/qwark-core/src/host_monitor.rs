use serde::Serialize;
use sysinfo::{Disks, System};

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DiskResourceSnapshot {
    pub name: String,
    pub mount_point: String,
    pub filesystem: String,
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub used_bytes: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HostResourceSnapshot {
    pub cpu_logical_threads: usize,
    pub cpu_physical_cores: Option<usize>,
    pub memory_total_bytes: u64,
    pub memory_used_bytes: u64,
    pub memory_available_bytes: u64,
    pub disks: Vec<DiskResourceSnapshot>,
    pub gpu: GpuResourceSnapshot,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GpuResourceSnapshot {
    /// None means detection has not been performed or is unsupported; it must
    /// not be interpreted as false (no GPU present).
    pub detected: Option<bool>,
    /// Device inventory is empty when no collector can enumerate GPUs.
    pub devices: Vec<GpuDeviceSnapshot>,
    /// True only when the collector obtained live telemetry, not merely a
    /// device name or a configured capacity.
    pub telemetry_available: bool,
    pub note: &'static str,
}

/// Backend support reported by a host collector. This describes detected
/// host/runtime capabilities; it does not guarantee that a given container
/// image can use the backend.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GpuBackend {
    Cuda,
    Hip,
    Vulkan,
    DirectMl,
    Metal,
    Unknown,
}

/// Host GPU inventory entry. Memory values remain optional because many
/// platform APIs expose device identity without reliable live VRAM telemetry.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GpuDeviceSnapshot {
    /// Stable host-collector identifier, never a user-supplied device path.
    pub id: String,
    pub name: String,
    pub vendor: Option<String>,
    pub backends: Vec<GpuBackend>,
    pub memory_total_bytes: Option<u64>,
    pub memory_available_bytes: Option<u64>,
    pub driver_version: Option<String>,
}

/// Provider boundary allows the API to use another collector or a test double.
pub trait HostResourceProvider: Send + Sync {
    fn snapshot(&self) -> HostResourceSnapshot;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemHostResourceProvider;

impl HostResourceProvider for SystemHostResourceProvider {
    fn snapshot(&self) -> HostResourceSnapshot {
        // Process enumeration is unnecessary for host-level CPU topology and
        // memory telemetry. Avoid `new_all`/`refresh_all` on this hot path.
        let mut system = System::new();
        system.refresh_cpu();
        system.refresh_memory();

        let disks = Disks::new_with_refreshed_list()
            .iter()
            .map(|disk| {
                let total_bytes = disk.total_space();
                let available_bytes = disk.available_space();
                DiskResourceSnapshot {
                    name: disk.name().to_string_lossy().into_owned(),
                    mount_point: disk.mount_point().to_string_lossy().into_owned(),
                    filesystem: disk.file_system().to_string_lossy().into_owned(),
                    total_bytes,
                    available_bytes,
                    used_bytes: total_bytes.saturating_sub(available_bytes),
                }
            })
            .collect();

        HostResourceSnapshot {
            cpu_logical_threads: system.cpus().len(),
            cpu_physical_cores: system.physical_core_count(),
            memory_total_bytes: system.total_memory(),
            memory_used_bytes: system.used_memory(),
            memory_available_bytes: system.available_memory(),
            disks,
            gpu: GpuResourceSnapshot {
                detected: None,
                devices: Vec::new(),
                telemetry_available: false,
                note: "GPU detection and VRAM telemetry are not implemented by this collector.",
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_snapshot_reports_consistent_memory_and_disk_values() {
        let snapshot = SystemHostResourceProvider.snapshot();
        assert!(snapshot.cpu_logical_threads > 0);
        assert!(snapshot.memory_total_bytes > 0);
        assert!(snapshot.memory_used_bytes <= snapshot.memory_total_bytes);
        assert!(snapshot.memory_available_bytes <= snapshot.memory_total_bytes);
        for disk in snapshot.disks {
            assert!(disk.available_bytes <= disk.total_bytes);
            assert_eq!(
                disk.used_bytes,
                disk.total_bytes.saturating_sub(disk.available_bytes)
            );
        }
    }

    #[test]
    fn gpu_telemetry_is_never_claimed_without_a_collector() {
        let snapshot = SystemHostResourceProvider.snapshot();
        assert_eq!(snapshot.gpu.detected, None);
        assert!(snapshot.gpu.devices.is_empty());
        assert!(!snapshot.gpu.telemetry_available);
    }
}


#[cfg(test)]
mod gpu_inventory_tests {
    use super::*;

    #[test]
    fn gpu_device_inventory_keeps_unavailable_memory_telemetry_unknown() {
        let device = GpuDeviceSnapshot {
            id: "gpu-0".into(),
            name: "Example GPU".into(),
            vendor: Some("Example Vendor".into()),
            backends: vec![GpuBackend::Vulkan],
            memory_total_bytes: None,
            memory_available_bytes: None,
            driver_version: None,
        };
        assert_eq!(device.memory_total_bytes, None);
        assert_eq!(device.memory_available_bytes, None);
    }

    #[test]
    fn gpu_backend_serialization_is_stable_snake_case() {
        assert_eq!(
            serde_json::to_string(&GpuBackend::DirectMl).unwrap(),
            "\"direct_ml\""
        );
        assert_eq!(
            serde_json::to_string(&GpuBackend::Cuda).unwrap(),
            "\"cuda\""
        );
    }
}
