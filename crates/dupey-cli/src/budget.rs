use std::sync::{Condvar, Mutex};

pub const MIB: u64 = 1 << 20;
const GIB_MB: u64 = 1024;
const FALLBACK_TOTAL_MEMORY_MB: u64 = 8 * GIB_MB;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HardwareProfile {
    pub logical_cores: usize,
    pub total_memory_mb: u64,
}

#[cfg(target_os = "macos")]
fn detect_total_memory_mb() -> u64 {
    let mut mem_bytes: u64 = 0;
    let mut size = std::mem::size_of::<u64>();
    let name = c"hw.memsize";
    // SAFETY: Standard read-only sysctlbyname query for macOS physical RAM size.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&mut mem_bytes as *mut u64).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && mem_bytes > 0 {
        mem_bytes / MIB
    } else {
        FALLBACK_TOTAL_MEMORY_MB
    }
}

#[cfg(target_os = "linux")]
fn detect_total_memory_mb() -> u64 {
    if let Ok(content) = std::fs::read_to_string("/proc/meminfo") {
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                if let Some(kb_str) = rest.split_whitespace().next() {
                    if let Ok(kb) = kb_str.parse::<u64>() {
                        if kb > 0 {
                            return kb / 1024;
                        }
                    }
                }
            }
        }
    }
    FALLBACK_TOTAL_MEMORY_MB
}

#[cfg(windows)]
fn detect_total_memory_mb() -> u64 {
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
    extern "system" {
        fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
    }
    let mut status = MemoryStatusEx {
        dw_length: std::mem::size_of::<MemoryStatusEx>() as u32,
        dw_memory_load: 0,
        ull_total_phys: 0,
        ull_avail_phys: 0,
        ull_total_page_file: 0,
        ull_avail_page_file: 0,
        ull_total_virtual: 0,
        ull_avail_virtual: 0,
        ull_avail_extended_virtual: 0,
    };
    // SAFETY: Properly sized MEMORYSTATUSEX struct passed to Win32 GlobalMemoryStatusEx.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    if ok != 0 && status.ull_total_phys > 0 {
        status.ull_total_phys / MIB
    } else {
        FALLBACK_TOTAL_MEMORY_MB
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn detect_total_memory_mb() -> u64 {
    FALLBACK_TOTAL_MEMORY_MB
}

pub fn detect_hardware() -> HardwareProfile {
    let logical_cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .max(1);
    HardwareProfile {
        logical_cores,
        total_memory_mb: detect_total_memory_mb(),
    }
}

pub fn default_threads_for(hw: HardwareProfile) -> usize {
    let cores = hw.logical_cores.max(1);
    let core_cap = if cores <= 4 {
        1
    } else if cores <= 8 {
        2
    } else {
        (cores / 3).clamp(2, 4)
    };
    let ram_cap = if hw.total_memory_mb <= 10 * GIB_MB {
        1
    } else if hw.total_memory_mb <= 18 * GIB_MB {
        2
    } else {
        4
    };
    core_cap.min(ram_cap).max(1)
}

pub fn default_memory_budget_bytes_for(hw: HardwareProfile) -> u64 {
    let cores = hw.logical_cores.max(1);
    let core_cap = if cores <= 4 { 256 * MIB } else { 512 * MIB };
    let ram_cap = if hw.total_memory_mb <= 6 * GIB_MB {
        128 * MIB
    } else if hw.total_memory_mb <= 10 * GIB_MB {
        256 * MIB
    } else {
        512 * MIB
    };
    core_cap.min(ram_cap)
}

pub fn default_threads() -> usize {
    default_threads_for(detect_hardware())
}

pub fn default_memory_budget_bytes() -> u64 {
    default_memory_budget_bytes_for(detect_hardware())
}

pub struct MemoryBudget {
    cap: u64,
    used: Mutex<u64>,
    freed: Condvar,
}

pub struct BudgetPermit<'a> {
    budget: &'a MemoryBudget,
    cost: u64,
}

impl MemoryBudget {
    pub fn new(cap: u64) -> Self {
        Self {
            cap,
            used: Mutex::new(0),
            freed: Condvar::new(),
        }
    }

    pub fn acquire(&self, cost: u64) -> BudgetPermit<'_> {
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        while *used != 0 && used.saturating_add(cost) > self.cap {
            used = self.freed.wait(used).unwrap_or_else(|e| e.into_inner());
        }
        *used += cost;
        BudgetPermit { budget: self, cost }
    }
}

impl Drop for BudgetPermit<'_> {
    fn drop(&mut self) {
        let mut used = self.budget.used.lock().unwrap_or_else(|e| e.into_inner());
        *used -= self.cost;
        self.budget.freed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn cost_above_cap_is_admitted_when_idle() {
        let budget = MemoryBudget::new(10);
        drop(budget.acquire(1_000));
        let _again = budget.acquire(10);
    }

    #[test]
    fn acquisition_over_cap_waits_for_release() {
        let budget = Arc::new(MemoryBudget::new(10));
        let first = budget.acquire(8);
        let admitted = Arc::new(AtomicBool::new(false));
        let waiter = {
            let (budget, admitted) = (Arc::clone(&budget), Arc::clone(&admitted));
            std::thread::spawn(move || {
                let _permit = budget.acquire(5);
                admitted.store(true, Ordering::SeqCst);
            })
        };
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !admitted.load(Ordering::SeqCst),
            "8 + 5 exceeds the cap of 10; the second file must wait"
        );
        drop(first);
        waiter.join().unwrap();
        assert!(admitted.load(Ordering::SeqCst));
    }

    #[test]
    fn costs_within_cap_run_together() {
        let budget = MemoryBudget::new(10);
        let _a = budget.acquire(4);
        let _b = budget.acquire(6);
    }

    #[test]
    fn default_threads_and_budget_gate_on_both_ram_and_cores() {
        let m1_8gb = HardwareProfile {
            logical_cores: 8,
            total_memory_mb: 8 * GIB_MB,
        };
        assert_eq!(default_threads_for(m1_8gb), 1);
        assert_eq!(default_memory_budget_bytes_for(m1_8gb), 256 * MIB);

        let laptop_12c_8gb = HardwareProfile {
            logical_cores: 12,
            total_memory_mb: 8 * GIB_MB,
        };
        assert_eq!(default_threads_for(laptop_12c_8gb), 1);
        assert_eq!(default_memory_budget_bytes_for(laptop_12c_8gb), 256 * MIB);

        let low_4gb = HardwareProfile {
            logical_cores: 8,
            total_memory_mb: 4 * GIB_MB,
        };
        assert_eq!(default_threads_for(low_4gb), 1);
        assert_eq!(default_memory_budget_bytes_for(low_4gb), 128 * MIB);

        let four_core_16gb = HardwareProfile {
            logical_cores: 4,
            total_memory_mb: 16 * GIB_MB,
        };
        assert_eq!(default_threads_for(four_core_16gb), 1);
        assert_eq!(default_memory_budget_bytes_for(four_core_16gb), 256 * MIB);

        let mid_8c_16gb = HardwareProfile {
            logical_cores: 8,
            total_memory_mb: 16 * GIB_MB,
        };
        assert_eq!(default_threads_for(mid_8c_16gb), 2);
        assert_eq!(default_memory_budget_bytes_for(mid_8c_16gb), 512 * MIB);

        let mid_16c_16gb = HardwareProfile {
            logical_cores: 16,
            total_memory_mb: 16 * GIB_MB,
        };
        assert_eq!(default_threads_for(mid_16c_16gb), 2);
        assert_eq!(default_memory_budget_bytes_for(mid_16c_16gb), 512 * MIB);

        let workstation = HardwareProfile {
            logical_cores: 16,
            total_memory_mb: 64 * GIB_MB,
        };
        assert_eq!(default_threads_for(workstation), 4);
        assert_eq!(default_memory_budget_bytes_for(workstation), 512 * MIB);
    }

    #[test]
    fn detect_hardware_reports_valid_host_bounds() {
        let hw = detect_hardware();
        assert!(hw.logical_cores >= 1);
        assert!(hw.total_memory_mb >= 512);
    }
}
