use crate::{Backend, EnableProjFsOutcome, Identity};
use anyhow::{Result, bail, ensure};
use std::{
    ffi::{OsStr, OsString}, fs::{self, File}, io,
    os::windows::{ffi::{OsStrExt, OsStringExt}, fs::{MetadataExt, OpenOptionsExt}, io::{AsRawHandle, FromRawHandle, OwnedHandle}, process::CommandExt},
    path::{Path, PathBuf}, process::{Command, Stdio}, ptr::{null, null_mut}, time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{ERROR_CANCELLED, ERROR_SUCCESS_REBOOT_REQUIRED, GetLastError, LocalFree, S_FALSE, S_OK, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Security::{Authorization::{ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW}, GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser},
    Storage::FileSystem::*,
    System::{
        Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize},
        IO::DeviceIoControl, Ioctl::*, SystemInformation::GetSystemDirectoryW,
        SystemServices::{IO_REPARSE_TAG_PROJFS, IO_REPARSE_TAG_PROJFS_TOMBSTONE},
        Threading::{CREATE_NO_WINDOW, GetCurrentProcess, GetExitCodeProcess, IsWow64Process2, OpenProcessToken, WaitForSingleObject},
    },
    UI::{
        Shell::{SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
        WindowsAndMessaging::SW_HIDE,
    },
};

pub fn wide(path: impl AsRef<OsStr>) -> Vec<u16> {
    path.as_ref().encode_wide().chain([0]).collect()
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

pub fn create_private(path: &Path) -> Result<()> {
    // SAFETY: TOKEN_USER is returned into pointer-aligned storage, SID and security
    // descriptor are consumed while live and both LocalAlloc allocations are freed.
    unsafe {
        let mut handle = null_mut();
        check(OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle))?;
        let token = OwnedHandle::from_raw_handle(handle);
        let mut storage = [0usize; 64];
        let mut size = 0;
        check(GetTokenInformation(token.as_raw_handle(), TokenUser, storage.as_mut_ptr().cast(), size_of_val(&storage) as u32, &mut size))?;
        let user = &*storage.as_ptr().cast::<TOKEN_USER>();
        let mut sid = null_mut();
        check(ConvertSidToStringSidW(user.User.Sid, &mut sid))?;
        let mut length = 0;
        while *sid.add(length) != 0 { length += 1; }
        let sid_text = String::from_utf16_lossy(std::slice::from_raw_parts(sid, length));
        LocalFree(sid.cast());
        let acl = wide(format!("D:P(A;OICI;FA;;;{sid_text})"));
        let mut descriptor = null_mut();
        check(ConvertStringSecurityDescriptorToSecurityDescriptorW(acl.as_ptr(), 1, &mut descriptor, null_mut()))?;
        let security = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: descriptor, bInheritHandle: 0 };
        let result = check(CreateDirectoryW(wide(path).as_ptr(), &security));
        LocalFree(descriptor);
        result?;
    }
    Ok(())
}

pub fn pin(path: &Path) -> Result<File> {
    let file = File::options().access_mode(FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS).open(path)?;
    ensure!(file.metadata()?.is_dir(), "不是目录：{}", path.display());
    Ok(file)
}

pub(super) fn open_relative(parent: File, root: &Path, relative: &Path, directory: bool) -> Result<File> {
    // Keep each directory open without FILE_SHARE_DELETE until the leaf is pinned.
    let mut parents = vec![parent];
    let mut path = root.to_owned();
    let mut parts = relative.iter().peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        if !directory && parts.peek().is_none() {
            return Ok(File::options().read(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path)?);
        }
        let child = pin(&path)?;
        ensure!(crate::ordinary(&child.metadata()?), "Cannot traverse a reparse point");
        parents.push(child);
    }
    parents.pop().ok_or_else(|| anyhow::anyhow!("Missing directory handle"))
}

pub fn file_identity(file: &File) -> Result<Identity> {
    // ReFS file IDs are 128 bits; the older BY_HANDLE_FILE_INFORMATION truncates them.
    let mut info = FILE_ID_INFO::default();
    // SAFETY: the information class matches the output buffer.
    check(unsafe { GetFileInformationByHandleEx(file.as_raw_handle(), FileIdInfo, (&raw mut info).cast(), size_of::<FILE_ID_INFO>() as u32) })?;
    Ok(Identity { volume: info.VolumeSerialNumber, file: info.FileId.Identifier })
}

pub fn identity(path: &Path) -> Result<Identity> { file_identity(&pin(path)?) }

fn reparse_tag(path: &Path) -> io::Result<Option<u32>> {
    let file = File::options().access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS).open(path)?;
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: the information class matches the output buffer.
    check(unsafe { GetFileInformationByHandleEx(file.as_raw_handle(), FileAttributeTagInfo, (&raw mut info).cast(), size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32) })?;
    Ok((info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0).then_some(info.ReparseTag))
}

pub fn is_projfs_reparse_point(path: &Path) -> io::Result<bool> {
    Ok(reparse_tag(path)? == Some(IO_REPARSE_TAG_PROJFS))
}

pub fn candidates(parent: &Path) -> Result<Vec<Backend>> {
    let directory = pin(parent)?;
    let mut system = [0u16; 32];
    let mut volume = [0u16; 1024];
    // SAFETY: all strings and writable buffers remain valid through the API calls.
    unsafe {
        check(GetVolumePathNameW(wide(parent).as_ptr(), volume.as_mut_ptr(), volume.len() as u32))?;
        if GetDriveTypeW(volume.as_ptr()) != 3 { return Ok(Vec::new()); }
        check(GetVolumeInformationByHandleW(directory.as_raw_handle(), null_mut(), 0, null_mut(), null_mut(), null_mut(), system.as_mut_ptr(), system.len() as u32))?;
    }
    let name = String::from_utf16_lossy(system.split(|c| *c == 0).next().unwrap_or_default());
    if name.eq_ignore_ascii_case("ReFS") { return Ok(vec![Backend::BlockClone]); }
    if !name.eq_ignore_ascii_case("NTFS") { return Ok(Vec::new()); }
    if cfg!(target_arch = "x86_64") {
        let mut process = 0;
        let mut native = 0;
        // SAFETY: both architecture outputs are writable and the pseudo-handle is valid.
        check(unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) })?;
        if native == 0xaa64 { return Ok(Vec::new()); }
    }
    Ok(vec![Backend::ProjFs])
}

fn system_directory() -> Result<PathBuf> {
    let mut path = [0u16; 1024];
    // SAFETY: the API is given the size of the writable buffer in UTF-16 units.
    let length = unsafe { GetSystemDirectoryW(path.as_mut_ptr(), path.len() as u32) } as usize;
    ensure!(length > 0 && length < path.len(), "无法获取系统目录");
    Ok(PathBuf::from(OsString::from_wide(&path[..length])))
}

struct ComApartmentGuard(bool);

impl ComApartmentGuard {
    fn initialize() -> Self {
        // SAFETY: ShellExecuteExW requires COM initialization on worker threads;
        // only balance CoUninitialize when CoInitializeEx returned S_OK or S_FALSE.
        let result = unsafe {
            CoInitializeEx(null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32)
        };
        Self(result == S_OK || result == S_FALSE)
    }
}

impl Drop for ComApartmentGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balanced with the successful CoInitializeEx on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

pub fn projfs_disabled() -> Result<bool> {
    let powershell = system_directory()?.join("WindowsPowerShell/v1.0/powershell.exe");
    let mut child = Command::new(&powershell).current_dir(powershell.parent().unwrap_or(Path::new("C:\\")))
        .creation_flags(CREATE_NO_WINDOW).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .args(["-NoProfile", "-NonInteractive", "-Command", "if ((Get-CimInstance -ClassName Win32_OptionalFeature -Filter \"Name='Client-ProjFS'\" -ErrorAction Stop).InstallState -eq 2) { exit 42 } else { exit 0 }"])
        .spawn()?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? { return Ok(status.code() == Some(42)); }
        if start.elapsed() > Duration::from_secs(6) {
            child.kill()?;
            child.wait()?;
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn start_projfs_installation() -> Result<Option<OwnedHandle>> {
    let system_dir = system_directory()?;
    let dism_path = system_dir.join("dism.exe");
    ensure!(dism_path.is_file(), "未找到系统工具：{}", dism_path.display());

    let _com_guard = ComApartmentGuard::initialize();
    let verb = wide("runas");
    let file = wide(&dism_path);
    let parameters = wide("/Online /Enable-Feature /FeatureName:Client-ProjFS /NoRestart /Quiet");
    let directory = wide(&system_dir);

    let mut execute_info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: verb.as_ptr(),
        lpFile: file.as_ptr(),
        lpParameters: parameters.as_ptr(),
        lpDirectory: directory.as_ptr(),
        nShow: SW_HIDE,
        ..Default::default()
    };

    // SAFETY: all wide string buffers outlive the synchronous ShellExecuteExW call.
    if unsafe { ShellExecuteExW(&raw mut execute_info) } == 0 {
        let error_code = unsafe { GetLastError() };
        if error_code == ERROR_CANCELLED {
            return Ok(None);
        }
        return Err(io::Error::from_raw_os_error(error_code as i32).into());
    }

    ensure!(!execute_info.hProcess.is_null(), "无法获取提权进程句柄");
    // SAFETY: ShellExecuteExW succeeded with SEE_MASK_NOCLOSEPROCESS and returned a valid handle.
    Ok(Some(unsafe { OwnedHandle::from_raw_handle(execute_info.hProcess) }))
}

pub fn enable_projfs() -> Result<EnableProjFsOutcome> {
    // DISM can still be servicing Windows after a timeout. Recheck the same
    // process rather than launching a second elevated operation or killing it.
    static PENDING: parking_lot::Mutex<Option<OwnedHandle>> = parking_lot::Mutex::new(None);
    const INSTALL_TIMEOUT_MS: u32 = 5 * 60 * 1000;
    let mut pending = PENDING.try_lock().ok_or_else(|| anyhow::anyhow!("正在启用 Windows 隔离组件"))?;
    let (process, timeout) = if let Some(process) = pending.take() {
        (process, 0)
    } else {
        let Some(process) = start_projfs_installation()? else {
            return Ok(EnableProjFsOutcome::Cancelled);
        };
        (process, INSTALL_TIMEOUT_MS)
    };
    // SAFETY: the owned process handle stays valid throughout the wait.
    match unsafe { WaitForSingleObject(process.as_raw_handle(), timeout) } {
        WAIT_OBJECT_0 => {}
        WAIT_TIMEOUT => {
            *pending = Some(process);
            return Ok(EnableProjFsOutcome::StillRunning);
        }
        WAIT_FAILED => return Err(io::Error::last_os_error().into()),
        result => bail!("等待启用 Windows 隔离组件时返回未知状态：{result}"),
    }

    let mut exit_code = 0u32;
    // SAFETY: process handle is valid and exit_code is writable.
    check(unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut exit_code) })?;
    projfs_exit_outcome(exit_code)
}

fn projfs_exit_outcome(exit_code: u32) -> Result<EnableProjFsOutcome> {
    match exit_code {
        0 => Ok(EnableProjFsOutcome::Enabled),
        ERROR_SUCCESS_REBOOT_REQUIRED => Ok(EnableProjFsOutcome::RestartRequired),
        code => bail!("启用 Windows 隔离组件失败（DISM 退出码 {code} / 0x{code:08x}）"),
    }
}

#[test]
fn projfs_dism_exit_codes() -> Result<()> {
    assert_eq!(projfs_exit_outcome(0)?, EnableProjFsOutcome::Enabled);
    assert_eq!(projfs_exit_outcome(3010)?, EnableProjFsOutcome::RestartRequired);
    assert!(projfs_exit_outcome(87).is_err());
    Ok(())
}

fn control<I, O>(file: &File, code: u32, input: &I, output: &mut O) -> io::Result<()> {
    let mut written = 0;
    // SAFETY: synchronous DeviceIoControl, no pointers are retained.
    check(unsafe { DeviceIoControl(file.as_raw_handle(), code,
        if size_of::<I>() == 0 { null() } else { std::ptr::from_ref(input).cast() }, size_of::<I>() as u32,
        if size_of::<O>() == 0 { null_mut() } else { std::ptr::from_mut(output).cast() }, size_of::<O>() as u32,
        &mut written, null_mut()) })
}

pub fn block_clone(input: &File, output: &File) -> io::Result<()> {
    let mut integrity = FSCTL_GET_INTEGRITY_INFORMATION_BUFFER::default();
    control(input, FSCTL_GET_INTEGRITY_INFORMATION, &(), &mut integrity)?;
    let cluster = u64::from(integrity.ClusterSizeInBytes).max(1);
    let meta = input.metadata()?;
    let settings = FSCTL_SET_INTEGRITY_INFORMATION_BUFFER { ChecksumAlgorithm: integrity.ChecksumAlgorithm, Reserved: 0, Flags: integrity.Flags };
    if let Err(error) = control(output, FSCTL_SET_INTEGRITY_INFORMATION, &settings, &mut ()) {
        // Dev Drive may reject setting an identical policy. A mismatch fails the clone itself.
        log::debug!("ReFS integrity setting: {error}");
    }
    control(output, FSCTL_SET_SPARSE, &FILE_SET_SPARSE_BUFFER { SetSparse: true }, &mut ())?;
    output.set_len(meta.len())?;
    let end = meta.len().div_ceil(cluster) * cluster;
    let limit = u64::from(u32::MAX) / cluster * cluster;
    let mut offset = 0;
    while offset < end {
        let length = (end - offset).min(limit);
        let request = DUPLICATE_EXTENTS_DATA { FileHandle: input.as_raw_handle(), SourceFileOffset: offset as i64, TargetFileOffset: offset as i64, ByteCount: length as i64 };
        control(output, FSCTL_DUPLICATE_EXTENTS_TO_FILE, &request, &mut ())?;
        offset += length;
    }
    if meta.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE == 0 {
        control(output, FSCTL_SET_SPARSE, &FILE_SET_SPARSE_BUFFER { SetSparse: false }, &mut ())?;
    }
    Ok(())
}

pub fn shared_clusters(base: &Path, member: &Path, volume: u64, bytes: u64) -> bool {
    // Flushing pending CoW writes costs more than comparing a small file directly.
    if bytes < 64 * 1024 { return false; }
    let extent = |path: &Path, writable: bool| {
        let file = File::options().read(true).write(writable).share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || metadata.len() != bytes || file_identity(&file).ok()?.volume != volume
            || metadata.file_attributes() & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_SPARSE_FILE
                | FILE_ATTRIBUTE_COMPRESSED | FILE_ATTRIBUTE_ENCRYPTED) != 0
        { return None; }
        if writable { file.sync_data().ok()?; }
        let mut info = FSCTL_GET_INTEGRITY_INFORMATION_BUFFER::default();
        control(&file, FSCTL_GET_INTEGRITY_INFORMATION, &(), &mut info).ok()?;
        let mut map = RETRIEVAL_POINTERS_BUFFER {
            ExtentCount: 0, StartingVcn: 0, Extents: [RETRIEVAL_POINTERS_BUFFER_0 { NextVcn: 0, Lcn: -1 }],
        };
        control(&file, FSCTL_GET_RETRIEVAL_POINTERS, &STARTING_VCN_INPUT_BUFFER { StartingVcn: 0 }, &mut map).ok()?;
        let [extent] = map.Extents;
        let length = u64::try_from(extent.NextVcn).ok()?.checked_mul(u64::from(info.ClusterSizeInBytes))?;
        (map.StartingVcn == 0 && map.ExtentCount == 1 && extent.Lcn >= 0 && length >= bytes)
            .then_some((file, extent.Lcn, length))
    };
    let Some((_member, cluster, length)) = extent(member, true) else { return false };
    extent(base, false).is_some_and(|(_, start, size)| start == cluster && size == length)
}

pub fn remove_tree(path: &Path) -> Result<()> {
    // Never descend through an arbitrary reparse point, even after the provider stops.
    for entry in fs::read_dir(path)? {
        let path = entry?.path();
        let metadata = fs::symlink_metadata(&path)?;
        if !crate::ordinary(&metadata) {
            match reparse_tag(&path)? {
                Some(IO_REPARSE_TAG_PROJFS) => (),
                Some(IO_REPARSE_TAG_PROJFS_TOMBSTONE) => {
                    // After the provider stops, deleted entries appear as name surrogates, never subtrees.
                    if metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
                        fs::remove_dir(&path)?;
                    } else {
                        fs::remove_file(&path)?;
                    }
                    continue;
                }
                Some(tag) => anyhow::bail!("拒绝清理未知重解析点（{tag:#010x}）：{}", path.display()),
                None => anyhow::bail!("清理时重解析标记已改变：{}", path.display()),
            }
        }
        if metadata.is_dir() { remove_tree(&path)?; } else { fs::remove_file(path)?; }
    }
    fs::remove_dir(path)?;
    Ok(())
}

pub fn move_new(source: &Path, target: &Path) -> Result<()> {
    // SAFETY: both strings are live and NUL-terminated. No replace or copy flags.
    check(unsafe { MoveFileExW(wide(source).as_ptr(), wide(target).as_ptr(), 0) })?;
    Ok(())
}

pub fn replace(target: &Path, staged: &Path, backup: &Path) -> Result<()> {
    // SAFETY: all paths are valid NUL-terminated UTF-16 for the synchronous call.
    check(unsafe { ReplaceFileW(wide(target).as_ptr(), wide(staged).as_ptr(), wide(backup).as_ptr(), 0, null(), null()) })?;
    Ok(())
}
