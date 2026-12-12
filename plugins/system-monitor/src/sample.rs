//! This Mac's CPU, memory and storage, read from macOS.

use std::{ffi::CStr, mem::MaybeUninit};

/// The CPU time all the cores have spent in each state since the Mac
/// started, in the kernel's ticks. Each count wraps at `u32::MAX`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ticks {
    pub user: u32,
    pub system: u32,
    pub idle: u32,
    pub nice: u32,
}

impl Ticks {
    /// How busy the cores were from `earlier` to these ticks, all together,
    /// from 0 to 100 percent; `None` when no tick passed between them.
    pub fn busy_since(self, earlier: Self) -> Option<f64> {
        let passed = |now: u32, then: u32| u64::from(now.wrapping_sub(then));
        let busy = passed(self.user, earlier.user)
            + passed(self.system, earlier.system)
            + passed(self.nice, earlier.nice);
        let total = busy + passed(self.idle, earlier.idle);
        if total == 0 {
            return None;
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "tick counts between two readings are far below 2^52"
        )]
        let share = busy as f64 * 100.0 / total as f64;
        Some(share)
    }
}

/// The page counts Memory Used is made of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pages {
    /// Anonymous memory: what apps and the system allocated, not file
    /// contents.
    pub internal: u64,
    /// The part of `internal` its owners marked purgeable, which the system
    /// takes back when it needs it.
    pub purgeable: u64,
    pub wired: u64,
    /// Pages the compressor occupies, holding other pages compressed.
    pub compressed: u64,
}

impl Pages {
    /// Memory Used, as Activity Monitor counts it: App Memory (anonymous
    /// pages less purgeable ones), Wired Memory and Compressed. Cached
    /// files and purgeable memory, which the system reclaims as it needs,
    /// are not counted.
    pub fn used(self) -> u64 {
        self.internal
            .saturating_sub(self.purgeable)
            .saturating_add(self.wired)
            .saturating_add(self.compressed)
    }
}

/// Memory used, and the physical memory, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Memory {
    pub used: u64,
    pub total: u64,
}

impl Memory {
    /// Memory used as a share of the physical memory, from 0 to 100
    /// percent.
    pub fn percent(self) -> f64 {
        if self.total == 0 {
            return 0.0;
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "a share shown to a whole percent"
        )]
        let share = self.used as f64 * 100.0 / self.total as f64;
        share.min(100.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pressure {
    Normal,
    Warning,
    Critical,
}

impl Pressure {
    // XNU bsd/kern/kern_memorystatus_notify.c converts the internal level
    // to NOTE_MEMORYSTATUS_PRESSURE_* (bsd/sys/event_private.h) for sysctl.
    fn from_dispatch(level: u32) -> Result<Self, String> {
        match level {
            1 => Ok(Self::Normal),
            2 => Ok(Self::Warning),
            4 => Ok(Self::Critical),
            _ => Err(format!("Unknown memory pressure level {level}")),
        }
    }
}

/// This Mac, as the monitor reads it.
pub struct System {
    /// The send right to this host's port, taken once: each
    /// `mach_host_self` adds a reference to it.
    host: libc::mach_port_t,
    /// The size of a page in the kernel's counts, in bytes.
    page: Result<u64, String>,
    /// The physical memory, in bytes, which does not change while the Mac
    /// runs.
    total: Result<u64, String>,
}

impl System {
    #[expect(unsafe_code, reason = "the host port comes only from mach_host_self")]
    #[expect(
        deprecated,
        reason = "libc points to the mach2 crate for this one call, which a new dependency would not justify"
    )]
    pub fn new() -> Self {
        // SAFETY: a plain call with no arguments; the right it returns is
        // kept for the life of the process.
        let host = unsafe { libc::mach_host_self() };
        Self {
            host,
            page: page_size(),
            total: physical_memory(),
        }
    }

    /// The CPU ticks of all the cores together, so far.
    #[expect(unsafe_code, reason = "CPU ticks come only from host_statistics")]
    pub fn ticks(&self) -> Result<Ticks, String> {
        let mut info = libc::host_cpu_load_info { cpu_ticks: [0; 4] };
        let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
        // SAFETY: `info` is a writable host_cpu_load_info, the struct the
        // HOST_CPU_LOAD_INFO flavor fills (<mach/host_info.h>), `count` is
        // its size in integers, and both outlive the call.
        let got = unsafe {
            libc::host_statistics(
                self.host,
                libc::HOST_CPU_LOAD_INFO,
                (&raw mut info).cast::<libc::integer_t>(),
                &raw mut count,
            )
        };
        if got != libc::KERN_SUCCESS {
            return Err(format!("host_statistics for the CPU ticks returned {got}"));
        }
        // In CPU_STATE_USER, _SYSTEM, _IDLE and _NICE's order
        // (<mach/machine.h>).
        let [user, system, idle, nice] = info.cpu_ticks;
        Ok(Ticks {
            user,
            system,
            idle,
            nice,
        })
    }

    /// Memory used, and the physical memory.
    #[expect(unsafe_code, reason = "page counts come only from host_statistics64")]
    pub fn memory(&self) -> Result<Memory, String> {
        let page = self.page.clone()?;
        let total = self.total.clone()?;
        let mut info = MaybeUninit::<libc::vm_statistics64>::zeroed();
        let mut count = libc::HOST_VM_INFO64_COUNT;
        // SAFETY: `info` is a writable vm_statistics64, the struct the
        // HOST_VM_INFO64 flavor fills (<mach/vm_statistics.h>), `count` is
        // its size in integers, and both outlive the call. A kernel whose
        // struct is shorter fills less of it and says so in `count`.
        let got = unsafe {
            libc::host_statistics64(
                self.host,
                libc::HOST_VM_INFO64,
                info.as_mut_ptr().cast::<libc::integer_t>(),
                &raw mut count,
            )
        };
        if got != libc::KERN_SUCCESS {
            return Err(format!("host_statistics64 for the memory returned {got}"));
        }
        // Revision 0 ends before the compressor and anonymous page counts.
        let required = std::mem::offset_of!(libc::vm_statistics64, internal_page_count)
            + size_of::<libc::natural_t>();
        if (count as usize) < required / size_of::<libc::integer_t>() {
            return Err("host_statistics64 omitted the anonymous page count".to_owned());
        }
        // SAFETY: it started zeroed, which is a valid vm_statistics64 of
        // plain integers, and host_statistics64 filled it.
        let info = unsafe { info.assume_init() };
        let pages = Pages {
            internal: u64::from(info.internal_page_count),
            purgeable: u64::from(info.purgeable_count),
            wired: u64::from(info.wire_count),
            compressed: u64::from(info.compressor_page_count),
        };
        Ok(Memory {
            used: pages.used().saturating_mul(page),
            total,
        })
    }

    #[expect(unsafe_code, reason = "the pressure level comes only from sysctl")]
    pub fn pressure() -> Result<Pressure, String> {
        // SAFETY: sysctl_memorystatus_vm_pressure_level returns a uint32_t.
        let level = unsafe { sysctl(c"kern.memorystatus_vm_pressure_level") }?;
        Pressure::from_dispatch(level)
    }

    #[expect(unsafe_code, reason = "swap use comes only from sysctl")]
    pub fn swap_used() -> Result<u64, String> {
        // SAFETY: vm.swapusage returns struct xsw_usage (<sys/sysctl.h>).
        let swap: libc::xsw_usage = unsafe { sysctl(c"vm.swapusage") }?;
        Ok(swap.xsu_used)
    }

    #[expect(unsafe_code, reason = "disk space comes from statfs")]
    pub fn disk_free() -> Result<u64, String> {
        let mut info = MaybeUninit::<libc::statfs>::zeroed();
        // SAFETY: a NUL-terminated path and writable storage for one statfs.
        if unsafe { libc::statfs(c"/System/Volumes/Data".as_ptr(), info.as_mut_ptr()) } != 0 {
            return Err(format!(
                "statfs for the data volume: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: statfs succeeded and filled this integer and byte array struct.
        let info = unsafe { info.assume_init() };
        info.f_bavail
            .checked_mul(u64::from(info.f_bsize))
            .ok_or_else(|| "Data volume free space overflowed".to_owned())
    }
}

/// The page size the kernel counts in, as `vm_stat` and Activity Monitor
/// take it.
#[expect(unsafe_code, reason = "the page size comes only from sysconf")]
fn page_size() -> Result<u64, String> {
    // SAFETY: sysconf takes a name and touches no memory of ours.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    u64::try_from(size)
        .ok()
        .filter(|size| *size > 0)
        .ok_or_else(|| format!("sysconf gave a page size of {size}"))
}

/// The physical memory, in bytes: `hw.memsize`.
#[expect(unsafe_code, reason = "the physical memory comes only from sysctl")]
fn physical_memory() -> Result<u64, String> {
    // SAFETY: hw.memsize holds a uint64_t.
    let bytes = unsafe { sysctl(c"hw.memsize") }?;
    if bytes == 0 {
        return Err("hw.memsize returned zero".to_owned());
    }
    Ok(bytes)
}

/// Read a fixed-size sysctl. The caller must supply its exact C output
/// type, consisting only of integers.
#[expect(
    unsafe_code,
    reason = "sysctlbyname writes into caller-provided storage"
)]
unsafe fn sysctl<T: Copy>(name: &CStr) -> Result<T, String> {
    let mut value = MaybeUninit::<T>::zeroed();
    let mut length = size_of::<T>();
    // SAFETY: name is NUL-terminated and the buffer holds length bytes.
    let got = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            &raw mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    if got != 0 {
        return Err(format!("{name:?}: {}", std::io::Error::last_os_error()));
    }
    if length != size_of::<T>() {
        return Err(format!("{name:?} returned an unexpected {length} bytes"));
    }
    // SAFETY: the full output was written and the caller guarantees its type.
    Ok(unsafe { value.assume_init() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticks(user: u32, system: u32, idle: u32, nice: u32) -> Ticks {
        Ticks {
            user,
            system,
            idle,
            nice,
        }
    }

    /// User, system and nice time are busy; idle is not; every core's ticks
    /// count alike, so the share is the whole machine's.
    #[test]
    fn busy_is_the_share_of_ticks_not_idle() {
        let before = ticks(1_000, 500, 8_000, 10);
        // 300 ticks in all over the second: 60 user, 30 system, 210 idle.
        assert_eq!(ticks(1_060, 530, 8_210, 10).busy_since(before), Some(30.0));
        assert_eq!(ticks(1_000, 500, 8_400, 10).busy_since(before), Some(0.0));
        assert_eq!(
            ticks(1_100, 500, 8_000, 110).busy_since(before),
            Some(100.0)
        );
        // No tick passed: nothing to say.
        assert_eq!(before.busy_since(before), None);
    }

    /// A count that passed `u32::MAX` since the last reading still counts
    /// what passed.
    #[test]
    fn a_wrapped_count_still_counts() {
        let before = ticks(u32::MAX - 49, 0, u32::MAX - 149, 0);
        let after = ticks(50, 0, 150, 0);
        assert_eq!(after.busy_since(before), Some(25.0));
    }

    /// Cached files and purgeable memory, which the system takes back as
    /// it needs, are not Memory Used.
    #[test]
    fn used_memory_leaves_out_what_the_system_reclaims() {
        let pages = Pages {
            internal: 1_000,
            purgeable: 100,
            wired: 300,
            compressed: 200,
        };
        assert_eq!(pages.used(), 1_400);
        let memory = Memory {
            used: 16 << 30,
            total: 64 << 30,
        };
        assert!((memory.percent() - 25.0).abs() < 1e-9);
    }

    #[test]
    fn pressure_is_the_dispatch_level() {
        assert_eq!(Pressure::from_dispatch(1), Ok(Pressure::Normal));
        assert_eq!(Pressure::from_dispatch(2), Ok(Pressure::Warning));
        assert_eq!(Pressure::from_dispatch(4), Ok(Pressure::Critical));
        assert!(Pressure::from_dispatch(3).is_err());
    }

    /// Exercise the native APIs on this Mac, including their output sizes.
    #[test]
    fn this_mac_reads() {
        let system = System::new();
        let memory = system.memory().unwrap();
        assert!(memory.total >= 1 << 30, "{memory:?}");
        assert!(memory.used > 0 && memory.used <= memory.total, "{memory:?}");
        let pressure = System::pressure().unwrap();
        let swap = System::swap_used().unwrap();
        let disk = System::disk_free().unwrap();
        println!("{memory:?}, pressure {pressure:?}, swap used {swap}, disk free {disk}");
        let first = system.ticks().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        let busy = system.ticks().unwrap().busy_since(first).unwrap();
        assert!((0.0..=100.0).contains(&busy), "{busy}");
    }
}
