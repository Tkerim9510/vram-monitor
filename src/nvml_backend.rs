//! Safe, explicit NVML loading for NVIDIA adapters.
//!
//! NVML is optional and is never loaded by bare DLL name. Modern drivers keep
//! an `nvml_loader.dll` shim in `System32` and the full library in the NVIDIA
//! driver store; legacy installs place `nvml.dll` under `NVIDIA Corporation\NVSMI`.
//! This module resolves an absolute path from those system-owned locations.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use nvml_wrapper::Nvml;

use crate::error::{Backend, Diagnostic, DiagnosticCategory, ErrorCode};
use crate::model::AdapterDescriptor;

#[derive(Debug)]
pub struct NvmlState {
    pub nvml: Nvml,
    pub device_index: u32,
}

/// Absolute candidate paths that are safe to probe in priority order.
pub fn standard_nvml_candidates(system_root: &Path, program_files: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let system32 = system_root.join("System32").join("nvml.dll");
    let nvsmi = program_files
        .join("NVIDIA Corporation")
        .join("NVSMI")
        .join("nvml.dll");
    candidates.push(system32);
    if nvsmi != candidates[0] {
        candidates.push(nvsmi);
    }
    candidates
}

fn driver_store_nvml_paths(system_root: &Path) -> Vec<PathBuf> {
    let repository = system_root
        .join("System32")
        .join("DriverStore")
        .join("FileRepository");
    let Ok(entries) = fs::read_dir(&repository) else {
        return Vec::new();
    };

    let mut candidates: Vec<(Option<std::time::SystemTime>, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if !name.starts_with("nv") || !name.contains(".inf_amd64") {
            continue;
        }
        let candidate = entry.path().join("nvml.dll");
        if !candidate.is_file() {
            continue;
        }
        let modified = fs::metadata(&candidate)
            .and_then(|metadata| metadata.modified())
            .ok();
        candidates.push((modified, candidate));
    }

    // Newest driver store package first; a deterministic path breaks ties.
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    candidates.into_iter().map(|(_, path)| path).collect()
}

/// Finds an existing NVML library in a system-owned NVIDIA location.
pub fn locate_nvml_dll() -> Option<PathBuf> {
    let system_root = env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let program_files = env::var_os("ProgramFiles")
        .map(PathBuf::from)
        .or_else(|| env::var_os("ProgramW6432").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));

    for candidate in standard_nvml_candidates(&system_root, &program_files) {
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    driver_store_nvml_paths(&system_root).into_iter().next()
}

/// Loads NVML using an absolute, explicitly resolved path.
pub fn load_nvml() -> Result<(Nvml, PathBuf), Diagnostic> {
    let Some(path) = locate_nvml_dll() else {
        return Err(Diagnostic::new(
            DiagnosticCategory::MissingDependency,
            "locate nvml.dll",
            Backend::Nvml,
            "NVML library not found in System32, NVSMI, or the NVIDIA driver store",
        ));
    };
    if !path.is_absolute() {
        return Err(Diagnostic::new(
            DiagnosticCategory::Internal,
            "locate nvml.dll",
            Backend::Nvml,
            format!(
                "Refusing to load NVML from a non-absolute path: {}",
                path.display()
            ),
        ));
    }

    let nvml = Nvml::builder()
        .lib_path(path.as_os_str())
        .init()
        .map_err(|error| {
            Diagnostic::new(
                DiagnosticCategory::BackendInit,
                "Nvml::init",
                Backend::Nvml,
                "NVML initialization failed",
            )
            .with_code(ErrorCode::nvml(error.to_string()))
        })?;
    Ok((nvml, path))
}

fn pci_ids_match(
    pci_device_id: u32,
    pci_sub_system_id: Option<u32>,
    adapter: &AdapterDescriptor,
) -> bool {
    let vendor_id = pci_device_id & 0xFFFF;
    let device_id = (pci_device_id >> 16) & 0xFFFF;
    if vendor_id != adapter.ids.vendor_id || device_id != adapter.ids.device_id {
        return false;
    }
    pci_sub_system_id.is_none_or(|subsystem| subsystem == adapter.ids.subsys_id)
}

/// Resolves the NVML device index that belongs to a discovered adapter by PCI IDs.
pub fn find_nvml_device_index(nvml: &Nvml, adapter: &AdapterDescriptor) -> Result<u32, Diagnostic> {
    let count = nvml.device_count().map_err(|error| {
        Diagnostic::new(
            DiagnosticCategory::BackendInit,
            "nvmlDeviceGetCount",
            Backend::Nvml,
            "NVML device count query failed",
        )
        .with_code(ErrorCode::nvml(error.to_string()))
    })?;
    let mut matches = Vec::new();
    for index in 0..count {
        let device = nvml.device_by_index(index).map_err(|error| {
            Diagnostic::new(
                DiagnosticCategory::BackendInit,
                "nvmlDeviceGetHandleByIndex",
                Backend::Nvml,
                format!("NVML device {index} unavailable"),
            )
            .with_code(ErrorCode::nvml(error.to_string()))
        })?;
        let pci = device.pci_info().map_err(|error| {
            Diagnostic::new(
                DiagnosticCategory::BackendInit,
                "nvmlDeviceGetPciInfo",
                Backend::Nvml,
                format!("NVML PCI information unavailable for device {index}"),
            )
            .with_code(ErrorCode::nvml(error.to_string()))
        })?;
        if pci_ids_match(pci.pci_device_id, pci.pci_sub_system_id, adapter) {
            matches.push(index);
        }
    }
    match matches.as_slice() {
        [index] => Ok(*index),
        [] => Err(Diagnostic::new(
            DiagnosticCategory::Driver,
            "nvmlDeviceGetPciInfo",
            Backend::Nvml,
            format!("No NVML device matches {} by PCI IDs", adapter.name),
        )),
        _ => Err(Diagnostic::new(
            DiagnosticCategory::Driver,
            "nvmlDeviceGetPciInfo",
            Backend::Nvml,
            format!("Multiple NVML devices match {}", adapter.name),
        )),
    }
}

/// Re-validates a cached NVML device index against the current adapter's PCI IDs.
/// A mismatch or unavailable device must invalidate cached metadata instead of
/// attributing another GPU's readings to the old adapter identity.
pub fn validate_nvml_device_index(
    nvml: &Nvml,
    adapter: &AdapterDescriptor,
    device_index: u32,
) -> Result<(), Diagnostic> {
    let device = nvml.device_by_index(device_index).map_err(|error| {
        Diagnostic::new(
            DiagnosticCategory::Driver,
            "nvmlDeviceGetHandleByIndex",
            Backend::Nvml,
            format!("Cached NVML device index {device_index} is no longer available"),
        )
        .with_code(ErrorCode::nvml(error.to_string()))
        .with_retryable(true)
    })?;
    let pci = device.pci_info().map_err(|error| {
        Diagnostic::new(
            DiagnosticCategory::Driver,
            "nvmlDeviceGetPciInfo",
            Backend::Nvml,
            format!("NVML PCI information unavailable for cached device index {device_index}"),
        )
        .with_code(ErrorCode::nvml(error.to_string()))
        .with_retryable(true)
    })?;
    if pci_ids_match(pci.pci_device_id, pci.pci_sub_system_id, adapter) {
        Ok(())
    } else {
        Err(Diagnostic::new(
            DiagnosticCategory::Driver,
            "nvmlDeviceGetPciInfo",
            Backend::Nvml,
            format!(
                "Cached NVML device index {device_index} no longer matches {} by PCI IDs",
                adapter.name
            ),
        )
        .with_retryable(true))
    }
}

pub fn init_nvml_for_adapter(adapter: &AdapterDescriptor) -> Result<NvmlState, Diagnostic> {
    let (nvml, _path) = load_nvml()?;
    let device_index = find_nvml_device_index(&nvml, adapter)?;
    Ok(NvmlState { nvml, device_index })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_candidates_are_absolute_and_ordered() {
        let candidates =
            standard_nvml_candidates(Path::new(r"C:\Windows"), Path::new(r"C:\Program Files"));
        assert_eq!(
            candidates,
            vec![
                PathBuf::from(r"C:\Windows\System32\nvml.dll"),
                PathBuf::from(r"C:\Program Files\NVIDIA Corporation\NVSMI\nvml.dll"),
            ]
        );
        assert!(candidates.iter().all(|path| path.is_absolute()));
    }

    #[test]
    fn pci_ids_match_nvidia_adapter() {
        let adapter = AdapterDescriptor::new(
            crate::model::AdapterLuid::new(0, 0x14C41),
            crate::model::StableAdapterKey {
                vendor_id: 0x10DE,
                device_id: 0x2803,
                subsys_id: 0x40FA_1458,
                name: "NVIDIA GeForce RTX 4060 Ti".to_string(),
                occurrence_index: 0,
            },
            "NVIDIA GeForce RTX 4060 Ti",
            crate::model::AdapterIds {
                vendor_id: 0x10DE,
                device_id: 0x2803,
                subsys_id: 0x40FA_1458,
                revision: 0xA1,
            },
            crate::model::AdapterTraits {
                is_hardware: Some(true),
                is_integrated: Some(false),
                has_display_output: Some(true),
                ..Default::default()
            },
            true,
            crate::model::AdapterTotals::known(8 * 1024 * 1024 * 1024, 16 * 1024 * 1024 * 1024),
        );
        assert!(pci_ids_match(0x2803_10DE, Some(0x40FA_1458), &adapter));
        assert!(!pci_ids_match(0x22BD_10DE, Some(0x40FA_1458), &adapter));
        assert!(!pci_ids_match(0x2803_10DE, Some(0x1234_5678), &adapter));
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU with NVML installed"]
    fn probe_nvml_loading_and_mapping() {
        let discovery = crate::gpu::discover_adapters();
        let adapter = discovery
            .adapters
            .iter()
            .find(|adapter| adapter.vendor == crate::model::Vendor::Nvidia)
            .expect("an NVIDIA adapter");
        let (nvml, path) = load_nvml().expect("load NVML safely");
        println!("NVML loaded from {}", path.display());
        let index = find_nvml_device_index(&nvml, adapter).expect("map NVIDIA adapter");
        let device = nvml.device_by_index(index).expect("NVML device");
        let pci = device.pci_info().expect("NVML PCI info");
        let memory = device.memory_info().expect("NVML memory info");
        println!(
            "mapped {} ({:?}) to NVML device {index}: pci_device_id=0x{:08X} subsys={:?}, used={} total={}",
            adapter.name,
            adapter.luid,
            pci.pci_device_id,
            pci.pci_sub_system_id,
            memory.used,
            memory.total
        );
    }
}
