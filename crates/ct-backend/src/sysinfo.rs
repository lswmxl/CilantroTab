//! 机器规格与「建议同时打开」估算，与现版 sysinfo.py 逐项对齐：
//! 字段 cores / ram_total_gb / ram_free_gb / disk_free_gb / recommended / os。
//! 内存口径与现版同源：Linux 用 sysconf(SC_PHYS_PAGES / SC_AVPHYS_PAGES)，
//! macOS 无 SC_AVPHYS_PAGES，可用量走 host_statistics64（free + inactive 页），
//! Windows 用 GlobalMemoryStatusEx；推荐数按总内存算（非可用内存）。

use serde_json::{json, Value};

fn read_mem() -> (u64, u64) {
    #[cfg(target_os = "windows")]
    {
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
        unsafe extern "system" {
            fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
        }
        let mut st = MemoryStatusEx {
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
        let ok = unsafe { GlobalMemoryStatusEx(&mut st) };
        if ok != 0 {
            return (st.ull_total_phys, st.ull_avail_phys);
        }
        (0, 0)
    }
    #[cfg(target_os = "macos")]
    {
        unsafe {
            let page = libc::sysconf(libc::_SC_PAGE_SIZE);
            let total_pages = libc::sysconf(libc::_SC_PHYS_PAGES);
            if page > 0 && total_pages > 0 {
                let mut stats: libc::vm_statistics64 = std::mem::zeroed();
                let mut count = (std::mem::size_of::<libc::vm_statistics64>()
                    / std::mem::size_of::<libc::integer_t>())
                    as libc::mach_msg_type_number_t;
                let kr = libc::host_statistics64(
                    libc::mach_host_self(),
                    libc::HOST_VM_INFO64,
                    &mut stats as *mut libc::vm_statistics64 as *mut libc::integer_t,
                    &mut count,
                );
                if kr == libc::KERN_SUCCESS {
                    let avail_pages = stats.free_count as u64 + stats.inactive_count as u64;
                    if avail_pages > 0 {
                        return (
                            (page as u64) * (total_pages as u64),
                            (page as u64) * avail_pages,
                        );
                    }
                }
            }
        }
        (0, 0)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        unsafe {
            let page = libc::sysconf(libc::_SC_PAGE_SIZE);
            let total_pages = libc::sysconf(libc::_SC_PHYS_PAGES);
            let avail_pages = libc::sysconf(libc::_SC_AVPHYS_PAGES);
            if page > 0 && total_pages > 0 && avail_pages > 0 {
                return (
                    (page as u64) * (total_pages as u64),
                    (page as u64) * (avail_pages as u64),
                );
            }
        }
        (0, 0)
    }
    #[cfg(not(any(target_os = "windows", unix)))]
    {
        (0, 0)
    }
}

fn disk_free(path: &std::path::Path) -> u64 {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        unsafe extern "system" {
            fn GetDiskFreeSpaceExW(
                dir: *const u16,
                free_avail: *mut u64,
                total: *mut u64,
                total_free: *mut u64,
            ) -> i32;
        }
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        let mut avail = 0u64;
        let mut total = 0u64;
        let mut free = 0u64;
        let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) };
        if ok != 0 {
            return avail;
        }
        0
    }
    #[cfg(not(target_os = "windows"))]
    {
        use std::ffi::CString;
        #[repr(C)]
        struct Statvfs {
            f_bsize: u64,
            f_frsize: u64,
            f_blocks: u64,
            f_bfree: u64,
            f_bavail: u64,
            f_files: u64,
            f_ffree: u64,
            f_favail: u64,
            f_fsid: u64,
            f_flag: u64,
            f_namemax: u64,
            f_spare: [i32; 6],
        }
        unsafe extern "C" {
            fn statvfs(path: *const i8, buf: *mut Statvfs) -> i32;
        }
        let c = match CString::new(path.to_string_lossy().as_bytes()) {
            Ok(c) => c,
            Err(_) => return 0,
        };
        let mut st: Statvfs = unsafe { std::mem::zeroed() };
        if unsafe { statvfs(c.as_ptr(), &mut st) } != 0 {
            return 0;
        }
        let unit = if st.f_frsize > 0 { st.f_frsize } else { st.f_bsize };
        st.f_bavail * unit
    }
}

fn os_string() -> String {
    #[cfg(target_os = "windows")]
    {
        "Windows".to_string()
    }
    #[cfg(target_os = "macos")]
    {
        let rel = std::process::Command::new("uname")
            .arg("-r")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        format!("Darwin {}", rel)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let rel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        format!("Linux {}", rel)
    }
    #[cfg(not(any(target_os = "windows", unix)))]
    {
        String::new()
    }
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

pub fn system_info() -> Value {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get() as i64)
        .unwrap_or(1)
        .max(1);
    let (total, free) = read_mem();
    let gib = 1073741824.0f64;
    let total_gb = total as f64 / gib;
    let free_gb = free as f64 / gib;
    let reserve = if total_gb <= 4.0 { 2.0 } else { 3.0 };
    let by_ram = if total_gb != 0.0 {
        ((total_gb - reserve) / 0.6).floor() as i64
    } else {
        cores
    };
    let recommended = by_ram.min(cores * 2).max(1);
    let home = crate::paths::app_home();
    let disk_free_gb = disk_free(&home) as f64 / gib;
    json!({
        "cores": cores,
        "ram_total_gb": round1(total_gb),
        "ram_free_gb": round1(free_gb),
        "disk_free_gb": round1(disk_free_gb),
        "recommended": recommended,
        "os": os_string(),
        "host_platform": crate::paths::platform_key(),
    })
}
