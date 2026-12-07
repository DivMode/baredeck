//! What a plugin's process costs, for the window's plugin list (ADR 0006
//! decision 11). Each figure comes from the system's call for one process:
//! `proc_pid_rusage` on macOS, `/proc/<pid>` on Linux, and
//! `GetProcessMemoryInfo` with `GetProcessTimes` on Windows. The window reads
//! them only while it is open, and only for the process IDs of plugins
//! BareDeck started; nothing here lists or looks for other processes.

use std::time::Duration;

/// What a process has used so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usage {
    /// Its memory in bytes: the footprint on macOS, as the `footprint` tool
    /// reports it; the resident set on Linux; private bytes on Windows.
    pub memory: u64,
    /// The CPU time it has used since it started, user and system together.
    pub cpu: Duration,
}

/// What process `pid` has used so far; `None` once it has gone, or when it
/// can't be read.
#[cfg(target_os = "macos")]
#[expect(
    unsafe_code,
    reason = "a process's usage is read only through proc_pid_rusage"
)]
pub fn read(pid: u32) -> Option<Usage> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::rusage_info_v4>::zeroed();
    // SAFETY: `info` is a writable rusage_info_v4, the struct the
    // RUSAGE_INFO_V4 flavor fills (<sys/resource.h>, <libproc.h>), and it
    // outlives the call.
    let read = unsafe {
        libc::proc_pid_rusage(
            pid,
            libc::RUSAGE_INFO_V4,
            info.as_mut_ptr().cast::<libc::rusage_info_t>(),
        )
    };
    if read != 0 {
        return None;
    }
    // SAFETY: it started zeroed, which is a valid rusage_info_v4 of plain
    // integers, and proc_pid_rusage filled it.
    let info = unsafe { info.assume_init() };
    // CPU times are in Mach absolute time units.
    let (numer, denom) = timebase()?;
    let ticks = u128::from(info.ri_user_time) + u128::from(info.ri_system_time);
    let nanos = ticks * u128::from(numer) / u128::from(denom);
    Some(Usage {
        memory: info.ri_phys_footprint,
        cpu: Duration::from_nanos(u64::try_from(nanos).ok()?),
    })
}

/// A Mach absolute time unit in nanoseconds, as a fraction: numerator and
/// denominator.
#[cfg(target_os = "macos")]
#[expect(
    unsafe_code,
    reason = "the Mach time unit comes only from mach_timebase_info"
)]
#[expect(
    deprecated,
    reason = "libc points to the mach2 crate for this one call, which a new dependency would not justify"
)]
fn timebase() -> Option<(u32, u32)> {
    let mut timebase = libc::mach_timebase_info { numer: 0, denom: 0 };
    // SAFETY: `timebase` is a writable mach_timebase_info
    // (<mach/mach_time.h>) that outlives the call.
    let got = unsafe { libc::mach_timebase_info(&raw mut timebase) };
    (got == 0 && timebase.denom != 0).then_some((timebase.numer, timebase.denom))
}

/// What process `pid` has used so far; `None` once it has gone, or when it
/// can't be read.
#[cfg(target_os = "linux")]
#[expect(
    unsafe_code,
    reason = "the clock tick that /proc counts CPU time in comes only from sysconf"
)]
pub fn read(pid: u32) -> Option<Usage> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    // A process that has exited and not been waited on has no VmRSS.
    let kilobytes: u64 = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .trim()
        .strip_suffix("kB")?
        .trim()
        .parse()
        .ok()?;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The program's name, the second field, is in parentheses and may hold
    // spaces and parentheses itself, so the fields are counted after the last
    // `)`: the first there is field 3, so utime (14) and stime (15) are the
    // 12th and 13th.
    let mut after_name = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
    let user: u64 = after_name.next()?.parse().ok()?;
    let system: u64 = after_name.next()?.parse().ok()?;
    // SAFETY: sysconf takes a name and touches no memory of ours.
    let per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let per_second = u128::try_from(per_second).ok().filter(|ticks| *ticks > 0)?;
    let nanos = (u128::from(user) + u128::from(system)) * 1_000_000_000 / per_second;
    Some(Usage {
        memory: kilobytes.checked_mul(1024)?,
        cpu: Duration::from_nanos(u64::try_from(nanos).ok()?),
    })
}

/// What process `pid` has used so far; `None` once it has gone, or when it
/// can't be read.
#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "a process's memory and times are read only through its Win32 API"
)]
pub fn read(pid: u32) -> Option<Usage> {
    use windows_sys::Win32::{
        Foundation::{FILETIME, STILL_ACTIVE},
        System::{
            ProcessStatus::{
                GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
            },
            Threading::{
                GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
    };

    use crate::service::Handle;

    // SAFETY: a plain call with no pointers; Handle closes what it returns.
    let process = Handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) });
    if process.0.is_null() {
        return None;
    }
    // A process that has exited opens as long as anything holds a handle to
    // it, and still reports its last figures.
    let mut code = 0_u32;
    // SAFETY: `process` is open with PROCESS_QUERY_LIMITED_INFORMATION, which
    // GetExitCodeProcess accepts, and `code` is a writable u32.
    let got = unsafe { GetExitCodeProcess(process.0, &raw mut code) };
    if got == 0 || i32::try_from(code) != Ok(STILL_ACTIVE) {
        return None;
    }
    let mut memory = PROCESS_MEMORY_COUNTERS_EX {
        cb: u32::try_from(std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>()).ok()?,
        ..Default::default()
    };
    // SAFETY: `process` is open with PROCESS_QUERY_LIMITED_INFORMATION, and
    // `memory` is a writable PROCESS_MEMORY_COUNTERS_EX whose `cb` gives its
    // size, which is how the call takes the extended struct.
    let got = unsafe {
        GetProcessMemoryInfo(
            process.0,
            (&raw mut memory).cast::<PROCESS_MEMORY_COUNTERS>(),
            memory.cb,
        )
    };
    if got == 0 {
        return None;
    }
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: `process` is open with PROCESS_QUERY_LIMITED_INFORMATION, and
    // each pointer is to a writable FILETIME that outlives the call.
    let got = unsafe {
        GetProcessTimes(
            process.0,
            &raw mut created,
            &raw mut exited,
            &raw mut kernel,
            &raw mut user,
        )
    };
    if got == 0 {
        return None;
    }
    // FILETIME counts 100-nanosecond intervals.
    let hundreds =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    let nanos = (u128::from(hundreds(kernel)) + u128::from(hundreds(user))) * 100;
    Some(Usage {
        memory: u64::try_from(memory.PrivateUsage).ok()?,
        cpu: Duration::from_nanos(u64::try_from(nanos).ok()?),
    })
}

#[cfg(test)]
mod tests {
    use std::{hint::black_box, time::Instant};

    use super::*;

    #[test]
    fn this_process_has_memory_and_its_cpu_time_grows_with_work() {
        let pid = std::process::id();
        let before = read(pid).expect("read this process");
        assert!(before.memory > 0, "{before:?}");
        // A little real work on this thread until the system's count moves
        // on: a clock tick is 10 ms on Linux and 15.6 ms on Windows, so a few
        // tens of milliseconds, with room for a busy machine.
        let started = Instant::now();
        let mut after = before;
        let mut sum = 0_u64;
        while after.cpu <= before.cpu && started.elapsed() < Duration::from_secs(2) {
            for step in 0..100_000_u64 {
                sum = black_box(sum.wrapping_add(step.wrapping_mul(step)));
            }
            after = read(pid).expect("read this process again");
        }
        assert!(
            after.cpu > before.cpu,
            "{before:?} then {after:?} after {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_process_that_has_exited_has_nothing_to_read() {
        let program = if cfg!(windows) { "cmd" } else { "true" };
        let mut command = std::process::Command::new(program);
        if cfg!(windows) {
            command.args(["/C", "exit"]);
        }
        let mut child = command.spawn().expect("start a child");
        let pid = child.id();
        child.wait().expect("wait for the child");
        // On Windows the handle in `child` would keep the process readable.
        drop(child);
        assert_eq!(read(pid), None);
    }
}
