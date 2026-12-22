//! The kernel's mount table. Never open a mount or stat a network path:
//! a disconnected share must not stall all of the monitor's keys.

use std::{
    borrow::Cow,
    ffi::{CStr, CString, OsStr, c_char},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

use core_foundation::{
    base::{CFAllocatorRef, CFType, CFTypeRef, TCFType},
    dictionary::{CFDictionary, CFMutableDictionaryRef},
    string::{CFString, CFStringRef},
};

use crate::sample::System;

const STARTUP: &CStr = c"/System/Volumes/Data";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Location {
    Startup,
    Local,
    Network,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volume {
    pub location: Location,
    /// For exact selection. Only the final component can reach a face.
    pub mount: PathBuf,
    pub free: Option<u64>,
}

impl System {
    pub fn volumes() -> Result<Vec<Volume>, String> {
        let table = mounts()?;
        let startup = table
            .iter()
            .find(|fs| field(&fs.f_mntonname) == Some(STARTUP))
            .and_then(apfs_container);
        let mut volumes = Vec::new();
        for fs in &table {
            let Some(path) = field(&fs.f_mntonname) else {
                continue;
            };
            let mount = Path::new(OsStr::from_bytes(path.to_bytes()));
            let Some(location) = location(fs, mount) else {
                continue;
            };
            // Hidden startup companions (Recovery, /nix) share the Mac's
            // space. Finder visibility alone says nothing about other drives.
            if location == Location::Local
                && fs.f_flags & libc::MNT_DONTBROWSE.cast_unsigned() != 0
                && startup.is_some()
                && apfs_container(fs) == startup
            {
                continue;
            }
            let free = if location == Location::Startup {
                // Keep the live local reading for the startup Data volume.
                startup_free()
            } else {
                available(fs)
            };
            volumes.push(Volume {
                location,
                mount: mount.to_owned(),
                free,
            });
        }
        volumes.sort_by(|a, b| (a.location, &a.mount).cmp(&(b.location, &b.mount)));
        Ok(volumes)
    }
}

#[expect(unsafe_code, reason = "read the startup volume with statfs")]
fn startup_free() -> Option<u64> {
    // SAFETY: statfs contains only integers and byte arrays, valid at zero.
    let mut info = unsafe { std::mem::zeroed::<libc::statfs>() };
    // SAFETY: a fixed NUL-terminated path and writable storage for one statfs.
    if unsafe { libc::statfs(STARTUP.as_ptr(), &raw mut info) } != 0 {
        return None;
    }
    available(&info)
}

fn available(fs: &libc::statfs) -> Option<u64> {
    // getfsstat uses -1 for undefined fields. An empty cache has no
    // geometry. A real volume with zero available blocks is full.
    if matches!(fs.f_bsize, 0 | u32::MAX)
        || matches!(fs.f_blocks, 0 | u64::MAX)
        || fs.f_bavail == u64::MAX
    {
        return None;
    }
    fs.f_bavail.checked_mul(u64::from(fs.f_bsize))
}

/// APFS names each volume /dev/disk<container>s<volume>.
fn apfs_container(fs: &libc::statfs) -> Option<&[u8]> {
    if field(&fs.f_fstypename)? != c"apfs" {
        return None;
    }
    let disk = field(&fs.f_mntfromname)?
        .to_bytes()
        .strip_prefix(b"/dev/disk")?;
    Some(&disk[..disk.iter().position(|&b| b == b's')?])
}

fn location(fs: &libc::statfs, mount: &Path) -> Option<Location> {
    if mount.as_os_str().as_bytes() == STARTUP.to_bytes() {
        return Some(Location::Startup);
    }
    if fs.f_flags & (libc::MNT_ROOTFS | libc::MNT_SNAPSHOT).cast_unsigned() != 0
        || mount.starts_with("/System")
        || mount.file_name().is_none()
    {
        return None;
    }
    let kind = field(&fs.f_fstypename)?.to_bytes();
    // A macOS guest can report a shared host folder with or without MNT_LOCAL.
    if matches!(
        kind,
        b"AppleVirtIOFS"
            | b"autofs"
            | b"devfs"
            | b"devicefs"
            | b"fdesc"
            | b"volfs"
            | b"nullfs"
            | b"tmpfs"
    ) {
        return None;
    }
    if fs.f_flags & libc::MNT_LOCAL.cast_unsigned() != 0 {
        // BSD disk numbers are assigned to disk images too.
        let name = disk_name(field(&fs.f_mntfromname)?)?;
        return physical(&name).then_some(Location::Local);
    }
    // The local VM file browser is a loopback NFS export. Never
    // interpret a share's source as a path, a label or a log message.
    if kind == b"nfs" && field(&fs.f_mntfromname).is_some_and(vm_browser) {
        return None;
    }
    Some(Location::Network)
}

fn disk_name(source: &CStr) -> Option<Cow<'_, CStr>> {
    let name = if let Some(path) = source.to_bytes_with_nul().strip_prefix(b"/dev/") {
        Cow::Borrowed(CStr::from_bytes_with_nul(path).ok()?)
    } else {
        // UserFS supplies <filesystem>://<BSD name>/<volume label>.
        // As in Disk Arbitration's DAInternal.c, stop at the first slash.
        let (_, path) = source.to_str().ok()?.split_once("://")?;
        let (device, _) = path.split_once('/')?;
        Cow::Owned(CString::new(device).ok()?)
    };
    name.to_bytes().starts_with(b"disk").then_some(name)
}

fn vm_browser(source: &CStr) -> bool {
    let mut parts = source.to_bytes().splitn(2, |b| *b == b':');
    let (Some(host), Some(export)) = (parts.next(), parts.next()) else {
        return false;
    };
    host.eq_ignore_ascii_case(b"orbstack")
        && export
            .strip_prefix(b"/")
            .is_some_and(|name| name.eq_ignore_ascii_case(host))
}

#[expect(unsafe_code, reason = "statfs contains arrays of signed C chars")]
fn field(bytes: &[c_char]) -> Option<&CStr> {
    // SAFETY: u8 and c_char have identical layout. Borrow exactly the
    // supplied bytes and look for the terminator within that slice.
    let bytes = unsafe { std::slice::from_raw_parts(bytes.as_ptr().cast(), bytes.len()) };
    CStr::from_bytes_until_nul(bytes).ok()
}

#[expect(unsafe_code, reason = "read cached statfs records from getfsstat")]
fn mounts() -> Result<Vec<libc::statfs>, String> {
    let error = || format!("getfsstat: {}", std::io::Error::last_os_error());
    // SAFETY: a null buffer asks for just the number of records.
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    let mut capacity = usize::try_from(count).map_err(|_| error())? + 1;
    loop {
        let bytes = i32::try_from(capacity * size_of::<libc::statfs>())
            .map_err(|_| "Mount table too large".to_owned())?;
        // SAFETY: statfs is all integers and byte arrays, valid at zero.
        let mut table = vec![unsafe { std::mem::zeroed::<libc::statfs>() }; capacity];
        // SAFETY: the buffer is writable for exactly `bytes` bytes.
        let count = unsafe { libc::getfsstat(table.as_mut_ptr(), bytes, libc::MNT_NOWAIT) };
        let count = usize::try_from(count).map_err(|_| error())?;
        if count < capacity {
            table.truncate(count);
            return Ok(table);
        }
        // Another volume mounted between calls. A full buffer may be short.
        capacity *= 2;
    }
}

#[expect(
    unsafe_code,
    reason = "macOS IOKitLib.h, BSD matching and registry lookup"
)]
#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOBSDNameMatching(port: u32, options: u32, name: *const c_char) -> CFMutableDictionaryRef;
    fn IOServiceGetMatchingService(port: u32, matching: CFMutableDictionaryRef) -> u32;
    fn IORegistryEntrySearchCFProperty(
        entry: u32,
        plane: *const c_char,
        key: CFStringRef,
        allocator: CFAllocatorRef,
        options: u32,
    ) -> CFTypeRef;
    fn IOObjectRelease(object: u32) -> i32;
}

/// Walk up from the BSD volume through any APFS container to the storage
/// device. IOStorageProtocolCharacteristics.h distinguishes internal and
/// external buses from disk images ("File") and RAM disks ("RAM").
#[expect(
    unsafe_code,
    reason = "IOKit registry objects and CF values cross the C ABI"
)]
fn physical(name: &CStr) -> bool {
    // SAFETY: the BSD name is NUL-terminated. Port 0 selects the default.
    let matching = unsafe { IOBSDNameMatching(0, 0, name.as_ptr()) };
    if matching.is_null() {
        return false;
    }
    // SAFETY: consumes the matching dictionary just created.
    let media = unsafe { IOServiceGetMatchingService(0, matching) };
    if media == 0 {
        return false;
    }
    let key = CFString::new("Protocol Characteristics");
    // SAFETY: the media right, plane name and key live through the search.
    // The returned CF property is owned independently of the media right.
    let property = unsafe {
        let property = IORegistryEntrySearchCFProperty(
            media,
            c"IOService".as_ptr(),
            key.as_concrete_TypeRef(),
            std::ptr::null(),
            1 | 2, // kIORegistryIterateRecursively | kIORegistryIterateParents
        );
        IOObjectRelease(media);
        property
    };
    if property.is_null() {
        return false;
    }
    // SAFETY: the successful search returns a retained CF object.
    let property = unsafe { CFType::wrap_under_create_rule(property) };
    let Some(protocol) = property.downcast_into::<CFDictionary>() else {
        return false;
    };
    let key = CFString::new("Physical Interconnect Location");
    let Some(value) = protocol.find(key.as_CFTypeRef()) else {
        return false;
    };
    // SAFETY: IOKit dictionaries contain CF values, borrowed while the
    // dictionary lives. Check the concrete type before reading the string.
    let location = unsafe { CFType::wrap_under_get_rule(*value) };
    location.downcast_into::<CFString>().is_some_and(|s| {
        matches!(
            s.to_string().as_str(),
            "Internal" | "External" | "Internal/External"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_and_userfs_mounts_identify_the_same_media() {
        for source in [
            c"/dev/disk4s1",
            c"exfat://disk4s1/Archive",
            c"fat://disk4s1/NO NAME",
        ] {
            assert_eq!(disk_name(source).as_deref(), Some(c"disk4s1"), "{source:?}");
        }
    }

    #[test]
    #[expect(unsafe_code, reason = "a blank kernel mount record for the test")]
    fn a_full_share_is_not_a_missing_reading_or_a_helper_mount() {
        // SAFETY: statfs contains only integers and byte arrays.
        let mut fs = unsafe { std::mem::zeroed::<libc::statfs>() };
        let mount = Path::new("/mnt/work");
        fs.f_fstypename[..3].copy_from_slice(&b"nfs".map(u8::cast_signed));
        assert_eq!(location(&fs, mount), Some(Location::Network));
        assert_eq!(available(&fs), None);
        fs.f_bsize = 4096;
        fs.f_blocks = 10;
        assert_eq!(available(&fs), Some(0));
        fs.f_bavail = 3;
        assert_eq!(available(&fs), Some(12_288));
        fs.f_bavail = u64::MAX;
        assert_eq!(available(&fs), None);
        // mount_smbfs -o nobrowse hides the share only from Finder.
        fs.f_fstypename[..5].copy_from_slice(&b"smbfs".map(u8::cast_signed));
        fs.f_flags = libc::MNT_DONTBROWSE.cast_unsigned();
        assert_eq!(location(&fs, mount), Some(Location::Network));
        assert_eq!(
            location(&fs, Path::new("/System/Volumes/Data")),
            Some(Location::Startup)
        );
        fs.f_fstypename[..6].copy_from_slice(&b"autofs".map(u8::cast_signed));
        assert_eq!(location(&fs, mount), None);
        // Guest shared folders can lack MNT_LOCAL, just like SMB.
        fs.f_flags = 0;
        fs.f_fstypename[..13].copy_from_slice(&b"AppleVirtIOFS".map(u8::cast_signed));
        assert_eq!(location(&fs, mount), None);
    }
}
