use std::{fs, io, path::Path};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::fs::File;

use anyhow::{Result, ensure};

use crate::Unavailable;

pub fn clone_file(source: &Path, target: &Path) -> Result<()> {
    let result = clone_new(source, target);
    match result {
        Err(error) if unsupported(&error) => Err(Unavailable(error.to_string()).into()),
        result => Ok(result?),
    }
}

fn unsupported(error: &io::Error) -> bool {
    #[cfg(target_os = "macos")]
    if error.raw_os_error() == Some(libc::ENOTSUP) { return true; }
    #[cfg(unix)]
    if matches!(error.raw_os_error(), Some(libc::EXDEV | libc::EOPNOTSUPP | libc::ENOTTY | libc::EINVAL | libc::ENOSYS)) {
        return true;
    }
    #[cfg(windows)]
    if matches!(error.raw_os_error(), Some(1 | 17 | 50 | 87)) {
        return true;
    }
    error.kind() == io::ErrorKind::Unsupported
}

#[cfg(target_os = "macos")]
fn clone_new(source: &Path, target: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let source = std::ffi::CString::new(source.as_os_str().as_bytes())?;
    let target = std::ffi::CString::new(target.as_os_str().as_bytes())?;
    // SAFETY: both paths remain live and NUL-terminated throughout the call.
    if unsafe { libc::clonefile(source.as_ptr(), target.as_ptr(), 0x0001 /* CLONE_NOFOLLOW */) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(any(target_os = "linux", windows))]
fn clone_new(source: &Path, target: &Path) -> io::Result<()> {
    let mut options = File::options();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let input = options.open(source)?;
    let output = File::options().read(true).write(true).create_new(true).open(target)?;
    #[cfg(windows)]
    let result = crate::windows::block_clone(&input, &output);
    #[cfg(target_os = "linux")]
    let result = {
        use std::os::fd::AsRawFd;
        // SAFETY: FICLONE borrows two live file descriptors for a synchronous operation.
        if unsafe { libc::ioctl(output.as_raw_fd(), 0x4004_9409 as _, input.as_raw_fd()) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    };
    if let Err(error) = result {
        drop(output);
        fs::remove_file(target)?;
        return Err(error);
    }
    let metadata = input.metadata()?;
    output.set_modified(metadata.modified()?)?;
    output.set_permissions(metadata.permissions())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn clone_new(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

pub(crate) fn shared_data(base: &Path, base_volume: u64, member: &Path, member_volume: u64, bytes: u64) -> bool {
    // Unknown or partial mappings are not evidence of equality. The caller reads the
    // contents instead, including on filesystems that don't expose clone information.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let open = |path: &Path, volume: u64| {
            let file = File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?;
            let metadata = file.metadata().ok()?;
            (metadata.is_file() && metadata.dev() == volume && metadata.len() == bytes).then_some(file)
        };
        let Some(member) = open(member, member_volume) else { return false };
        let Some(base) = open(base, base_volume) else { return false };
        #[cfg(target_os = "linux")]
        { shared_extents(&base, &member, bytes) }
        #[cfg(target_os = "macos")]
        { base_volume == member_volume && clone_id(&member).is_some_and(|id| clone_id(&base) == Some(id)) }
    }
    #[cfg(windows)]
    { base_volume == member_volume && crate::windows::shared_clusters(base, member, base_volume, bytes) }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    { let _ = (base, base_volume, member, member_volume, bytes); false }
}

#[cfg(target_os = "linux")]
fn shared_extents(base: &File, member: &File, bytes: u64) -> bool {
    use std::os::fd::AsRawFd;

    // Linux's FIEMAP ioctl encodes only the header size; the extent array follows it.
    #[repr(C)]
    #[derive(Default)]
    struct Header {
        start: u64, length: u64, flags: u32, mapped: u32, capacity: u32, reserved: u32,
    }
    #[repr(C)]
    #[derive(Default, PartialEq)]
    struct Extent {
        logical: u64, physical: u64, length: u64, reserved: [u64; 2], flags: u32, padding: [u32; 3],
    }
    #[repr(C)]
    #[derive(Default)]
    struct Mapping { header: Header, extents: [Extent; 8] }

    fn query(file: &File, bytes: u64) -> Option<Mapping> {
        const SYNC: u32 = 1;
        const LAST: u32 = 1;
        const SHARED: u32 = 0x2000;
        let mut map = Mapping::default();
        map.header.length = u64::MAX;
        map.header.flags = SYNC;
        map.header.capacity = map.extents.len() as u32;
        let request = libc::_IOWR::<Header>(b'f'.into(), 11);
        // SAFETY: the header advertises exactly the number of writable extents allocated after it.
        if unsafe { libc::ioctl(file.as_raw_fd(), request, &raw mut map) } != 0 { return None; }
        let extents = map.extents.get(..map.header.mapped as usize)?;
        if extents.last()?.flags != (SHARED | LAST) { return None; }
        let mut end = 0u64;
        for extent in extents {
            if extent.logical != end || extent.physical == 0 || (extent.flags & !LAST) != SHARED { return None; }
            end = end.checked_add(extent.length)?;
        }
        (end >= bytes).then_some(map)
    }

    let Some(member) = query(member, bytes) else { return false };
    query(base, bytes).is_some_and(|base| base.header.mapped == member.header.mapped && base.extents == member.extents)
}

#[cfg(target_os = "macos")]
fn clone_id(file: &File) -> Option<u64> {
    use std::os::fd::AsRawFd;
    let mut attributes = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT, reserved: 0, commonattr: libc::ATTR_CMN_RETURNED_ATTRS,
        volattr: 0, dirattr: 0, fileattr: 0, forkattr: libc::ATTR_CMNEXT_CLONEID,
    };
    #[repr(C)]
    #[derive(Default)]
    struct Reply { length: u32, returned: [u32; 5], clone_id: u64 }
    let mut reply = Reply::default();
    // SAFETY: the length and five returned attribute masks occupy 24 bytes before the u64 stream ID.
    let status = unsafe {
        libc::fgetattrlist(file.as_raw_fd(), (&raw mut attributes).cast(), (&raw mut reply).cast(),
            size_of::<Reply>(), libc::FSOPT_ATTR_CMN_EXTENDED)
    };
    (status == 0 && reply.length as usize == size_of::<Reply>()
        && reply.returned[4] & libc::ATTR_CMNEXT_CLONEID != 0 && reply.clone_id != 0).then_some(reply.clone_id)
}

pub(crate) fn clone_contents(source: &Path, target: &Path, check: &dyn Fn() -> Result<()>) -> Result<()> {
    let mut directories = vec![(source.to_owned(), target.to_owned())];
    while let Some((source, target)) = directories.pop() {
        for entry in fs::read_dir(source)? {
            check()?;
            let entry = entry?;
            let from = entry.path();
            let to = target.join(entry.file_name());
            let metadata = fs::symlink_metadata(&from)?;
            ensure!(crate::ordinary(&metadata), "基线包含链接或特殊文件：{}", from.display());
            if metadata.is_dir() {
                fs::create_dir(&to)?;
                directories.push((from, to));
            } else {
                clone_file(&from, &to)?;
            }
        }
    }
    Ok(())
}
