//! Native Windows fallback for per-process dedicated GPU memory.
//!
//! Under WDDM, NVML always reports `NVML_VALUE_NOT_AVAILABLE` for a process's
//! used GPU memory. Windows exposes the real per-process numbers through the
//! PDH counter `\GPU Process Memory(*)\Dedicated Usage`. Its instance names
//! contain the adapter LUID, which we match against the NVIDIA DXGI adapter.

use std::collections::HashMap;
use std::mem::size_of;

use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, IDXGIFactory1,
};
use windows::Win32::System::Performance::{
    PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_LARGE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA,
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhOpenQueryW,
};
use windows::core::{PCWSTR, PWSTR, w};

const NVIDIA_VENDOR_ID: u32 = 0x10DE;
const GPU_PROCESS_MEMORY_PATH: PCWSTR = w!("\\GPU Process Memory(*)\\Dedicated Usage");
const PDH_STATUS_VALID_DATA: u32 = 0;
const PDH_STATUS_NEW_DATA: u32 = 1;
const PDH_ERROR_SUCCESS: u32 = 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AdapterLuid {
    /// High 32 bits of the 64-bit locally unique identifier.
    pub high: u32,
    /// Low 32 bits of the 64-bit locally unique identifier.
    pub low: u32,
}

/// Reads dedicated per-process GPU memory for the NVIDIA DXGI adapter.
pub struct GpuCounters {
    adapter_luid: AdapterLuid,
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
}

impl GpuCounters {
    /// Finds the NVIDIA DXGI adapter and opens the Windows PDH query.
    pub fn new() -> Result<Self, String> {
        let adapter_luid = find_nvidia_adapter_luid()?;

        let mut query = PDH_HQUERY::default();
        let status = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) };
        if status != PDH_ERROR_SUCCESS {
            return Err(pdh_error("PdhOpenQueryW", status));
        }

        let mut counter = PDH_HCOUNTER::default();
        let status =
            unsafe { PdhAddEnglishCounterW(query, GPU_PROCESS_MEMORY_PATH, 0, &mut counter) };
        if status != PDH_ERROR_SUCCESS {
            unsafe {
                let _ = PdhCloseQuery(query);
            }
            return Err(pdh_error("PdhAddEnglishCounterW", status));
        }

        Ok(Self {
            adapter_luid,
            query,
            counter,
        })
    }

    /// Returns dedicated memory in bytes for every process using this adapter.
    pub fn read(&self) -> Result<HashMap<u32, u64>, String> {
        let status = unsafe { PdhCollectQueryData(self.query) };
        if status != PDH_ERROR_SUCCESS {
            return Err(pdh_error("PdhCollectQueryData", status));
        }

        let mut buffer_size = 0u32;
        let mut item_count = 0u32;
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_LARGE,
                &mut buffer_size,
                &mut item_count,
                None,
            )
        };
        if status == PDH_ERROR_SUCCESS {
            // No instances: no process currently has GPU memory counters.
            return Ok(HashMap::new());
        }
        if status != PDH_MORE_DATA {
            return Err(pdh_error("PdhGetFormattedCounterArrayW", status));
        }
        if buffer_size == 0 || item_count == 0 {
            return Ok(HashMap::new());
        }

        let item_size = size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
        // The instance list can change between sizing and reading. Retry a
        // few times with the larger buffer size reported by PDH.
        for _ in 0..4 {
            let capacity = (buffer_size as usize).div_ceil(item_size).max(1);
            let mut items = vec![PDH_FMT_COUNTERVALUE_ITEM_W::default(); capacity];
            let mut bytes = (items.len() * item_size) as u32;
            let mut count = item_count;

            let status = unsafe {
                PdhGetFormattedCounterArrayW(
                    self.counter,
                    PDH_FMT_LARGE,
                    &mut bytes,
                    &mut count,
                    Some(items.as_mut_ptr()),
                )
            };
            if status == PDH_MORE_DATA {
                buffer_size = bytes
                    .max(buffer_size.saturating_mul(2))
                    .max(item_size as u32);
                item_count = count;
                continue;
            }
            if status != PDH_ERROR_SUCCESS {
                return Err(pdh_error("PdhGetFormattedCounterArrayW", status));
            }

            let mut by_pid: HashMap<u32, u64> = HashMap::new();
            for item in items.iter().take(count as usize) {
                // Only use entries with a valid status and a real value.
                if item.FmtValue.CStatus != PDH_STATUS_VALID_DATA
                    && item.FmtValue.CStatus != PDH_STATUS_NEW_DATA
                {
                    continue;
                }
                let value = unsafe { item.FmtValue.Anonymous.largeValue };
                if value <= 0 {
                    continue;
                }
                let Some(name) = pwstr_to_string(item.szName) else {
                    continue;
                };
                let Some(instance) = parse_pdh_instance(&name) else {
                    continue;
                };
                if instance.luid != self.adapter_luid {
                    continue;
                }
                let entry = by_pid.entry(instance.pid).or_insert(0);
                *entry = entry.saturating_add(value as u64);
            }
            return Ok(by_pid);
        }

        Err("PDH counter instance list kept changing".to_string())
    }
}

impl Drop for GpuCounters {
    fn drop(&mut self) {
        unsafe {
            let _ = PdhCloseQuery(self.query);
        }
    }
}

/// Finds the NVIDIA display adapter through DXGI and returns its LUID.
fn find_nvidia_adapter_luid() -> Result<AdapterLuid, String> {
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.map_err(|e| format!("DXGI factory: {e}"))?;

    let mut best: Option<(usize, AdapterLuid)> = None;
    let software_flag = DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32;

    for index in 0..64u32 {
        let adapter = match unsafe { factory.EnumAdapters1(index) } {
            Ok(adapter) => adapter,
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(error) => return Err(format!("DXGI adapter enumeration: {error}")),
        };
        let desc =
            unsafe { adapter.GetDesc1() }.map_err(|e| format!("DXGI adapter description: {e}"))?;
        if desc.VendorId != NVIDIA_VENDOR_ID || (desc.Flags & software_flag) != 0 {
            continue;
        }
        let luid = AdapterLuid {
            high: desc.AdapterLuid.HighPart as u32,
            low: desc.AdapterLuid.LowPart,
        };
        let dedicated = desc.DedicatedVideoMemory;
        if best.is_none_or(|(best_memory, _)| dedicated > best_memory) {
            best = Some((dedicated, luid));
        }
    }

    best.map(|(_, luid)| luid)
        .ok_or_else(|| "no NVIDIA display adapter found".to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PdhInstance {
    pid: u32,
    luid: AdapterLuid,
}

/// Parses an instance name such as
/// `pid_44968_luid_0x00000000_0x00016A7B_phys_0`.
fn parse_pdh_instance(name: &str) -> Option<PdhInstance> {
    let mut parts = name.split('_');
    if !parts.next()?.eq_ignore_ascii_case("pid") {
        return None;
    }
    let pid = parts.next()?.parse::<u32>().ok()?;
    if !parts.next()?.eq_ignore_ascii_case("luid") {
        return None;
    }
    let high = parse_hex_u32(parts.next()?)?;
    let low = parse_hex_u32(parts.next()?)?;
    if !parts.next()?.eq_ignore_ascii_case("phys") {
        return None;
    }
    parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(PdhInstance {
        pid,
        luid: AdapterLuid { high, low },
    })
}

fn parse_hex_u32(text: &str) -> Option<u32> {
    let hex = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))?;
    if hex.is_empty() || hex.len() > 8 {
        return None;
    }
    u32::from_str_radix(hex, 16).ok()
}

fn pwstr_to_string(ptr: PWSTR) -> Option<String> {
    if ptr.0.is_null() {
        return None;
    }
    let mut len = 0usize;
    while len < 1024 {
        let unit = unsafe { *ptr.0.add(len) };
        if unit == 0 {
            break;
        }
        len += 1;
    }
    if len == 0 || len >= 1024 {
        return None;
    }
    let units = unsafe { std::slice::from_raw_parts(ptr.0, len) };
    Some(String::from_utf16_lossy(units))
}

fn pdh_error(operation: &str, status: u32) -> String {
    format!("{operation} failed (0x{status:08X})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_process_instance_name() {
        let parsed = parse_pdh_instance("pid_44968_luid_0x00000000_0x00016A7B_phys_0");
        assert_eq!(
            parsed,
            Some(PdhInstance {
                pid: 44968,
                luid: AdapterLuid {
                    high: 0,
                    low: 0x0001_6A7B,
                },
            })
        );
    }

    #[test]
    fn parses_negative_high_luid_as_bit_pattern() {
        let parsed = parse_pdh_instance("pid_7_luid_0x80000001_0xABCDEF01_phys_2");
        assert_eq!(
            parsed,
            Some(PdhInstance {
                pid: 7,
                luid: AdapterLuid {
                    high: 0x8000_0001,
                    low: 0xABCD_EF01,
                },
            })
        );
    }

    #[test]
    fn rejects_non_process_or_malformed_instance_names() {
        assert_eq!(
            parse_pdh_instance("luid_0x00000000_0x00016A7B_phys_0"),
            None
        );
        assert_eq!(parse_pdh_instance("pid__luid_0x0_0x1_phys_0"), None);
        assert_eq!(parse_pdh_instance("pid_5_luid_0x0_0x1_phys_0_extra"), None);
        assert_eq!(parse_pdh_instance("pid_5_luid_123_0x1_phys_0"), None);
        assert_eq!(
            parse_pdh_instance("pid_5_luid_0x123456789_0x1_phys_0"),
            None
        );
        assert_eq!(parse_pdh_instance("pid_5_luid_0x0_0x1_gpu_0"), None);
        assert_eq!(parse_pdh_instance(""), None);
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU and Windows GPU performance counters"]
    fn probe_hardware_counters() {
        let counters = GpuCounters::new().expect("open Windows GPU counters");
        let reading = counters.read().expect("read Windows GPU counters");
        let mut entries: Vec<_> = reading.into_iter().collect();
        entries.sort_unstable_by(|a, b| b.1.cmp(&a.1));
        println!("NVIDIA LUID {:?}", counters.adapter_luid);
        for (pid, bytes) in entries {
            println!("pid {pid}: {bytes} bytes");
        }
    }
}
