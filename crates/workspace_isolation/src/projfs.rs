use crate::{Identity, Unavailable, identity, ordinary, windows::{is_projfs_reparse_point, wide}};
use anyhow::{Result, bail, ensure};
use parking_lot::Mutex;
use std::{
    collections::BTreeMap, ffi::{OsString, c_void}, fs,
    io::{self, Read, Seek, SeekFrom}, os::windows::{ffi::OsStringExt, fs::{MetadataExt, OpenOptionsExt}},
    path::{Component, Path, PathBuf}, ptr::{null, null_mut}, sync::{LazyLock, OnceLock},
};
use uuid::Uuid;
use windows_sys::{
    Win32::{
        Foundation::{
            ERROR_FILE_SYSTEM_VIRTUALIZATION_BUSY, ERROR_FILE_SYSTEM_VIRTUALIZATION_PROVIDER_UNKNOWN,
            ERROR_FILE_SYSTEM_VIRTUALIZATION_UNAVAILABLE, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_FUNCTION,
            ERROR_MOD_NOT_FOUND, ERROR_NOT_SUPPORTED, ERROR_OLD_WIN_VERSION, ERROR_PROC_NOT_FOUND,
            E_NOTIMPL, FreeLibrary,
        },
        Storage::{FileSystem::FILE_FLAG_OPEN_REPARSE_POINT, ProjectedFileSystem::*},
        System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32},
    },
    core::{GUID, HRESULT, PCWSTR},
};

type Handle = PRJ_NAMESPACE_VIRTUALIZATION_CONTEXT;
type Buffer = PRJ_DIR_ENTRY_BUFFER_HANDLE;
struct Api {
    mark: unsafe extern "system" fn(PCWSTR, PCWSTR, *const PRJ_PLACEHOLDER_VERSION_INFO, *const GUID) -> HRESULT,
    start: unsafe extern "system" fn(PCWSTR, *const PRJ_CALLBACKS, *const c_void, *const PRJ_STARTVIRTUALIZING_OPTIONS, *mut Handle) -> HRESULT,
    stop: unsafe extern "system" fn(Handle),
    info: unsafe extern "system" fn(Handle, *mut PRJ_VIRTUALIZATION_INSTANCE_INFO) -> HRESULT,
    compare: unsafe extern "system" fn(PCWSTR, PCWSTR) -> i32,
    matches: unsafe extern "system" fn(PCWSTR, PCWSTR) -> bool,
    fill: unsafe extern "system" fn(PCWSTR, *const PRJ_FILE_BASIC_INFO, Buffer) -> HRESULT,
    placeholder: unsafe extern "system" fn(Handle, PCWSTR, *const PRJ_PLACEHOLDER_INFO, u32) -> HRESULT,
    allocate: unsafe extern "system" fn(Handle, usize) -> *mut c_void,
    free: unsafe extern "system" fn(*const c_void),
    write: unsafe extern "system" fn(Handle, *const GUID, *const c_void, u64, u32) -> HRESULT,
    state: unsafe extern "system" fn(PCWSTR, *mut PRJ_FILE_STATE) -> HRESULT,
}

fn api() -> Result<&'static Api> {
    static API: OnceLock<Api> = OnceLock::new();
    if let Some(api) = API.get() { return Ok(api); }
    // SAFETY: resolve only documented ProjFS exports from System32. The winning
    // module stays loaded for the process lifetime, including outstanding callbacks.
    unsafe {
        let module = LoadLibraryExW(wide("ProjectedFSLib.dll").as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if module.is_null() { return Err(Unavailable(format!("无法加载 ProjFS：{}", io::Error::last_os_error())).into()); }
        macro_rules! symbol {
            ($name:literal) => {{
                let Some(function) = GetProcAddress(module, concat!($name, "\0").as_ptr()) else {
                    FreeLibrary(module);
                    return Err(Unavailable(format!("系统缺少 {}", $name)).into());
                };
                std::mem::transmute::<unsafe extern "system" fn() -> isize, _>(function)
            }};
        }
        let api = Api {
            mark: symbol!("PrjMarkDirectoryAsPlaceholder"), start: symbol!("PrjStartVirtualizing"),
            stop: symbol!("PrjStopVirtualizing"), info: symbol!("PrjGetVirtualizationInstanceInfo"),
            compare: symbol!("PrjFileNameCompare"), matches: symbol!("PrjFileNameMatch"),
            fill: symbol!("PrjFillDirEntryBuffer"), placeholder: symbol!("PrjWritePlaceholderInfo"),
            allocate: symbol!("PrjAllocateAlignedBuffer"), free: symbol!("PrjFreeAlignedBuffer"),
            write: symbol!("PrjWriteFileData"), state: symbol!("PrjGetOnDiskFileState"),
        };
        if API.set(api).is_err() { FreeLibrary(module); }
    }
    API.get().ok_or_else(|| anyhow::anyhow!("ProjFS 未初始化"))
}

fn check(operation: &str, result: HRESULT) -> Result<()> {
    if result >= 0 { return Ok(()); }
    let status = result as u32;
    let unavailable = result == E_NOTIMPL || (status & 0xffff_0000 == 0x8007_0000 && matches!(
        status & 0xffff,
        ERROR_NOT_SUPPORTED | ERROR_INVALID_FUNCTION | ERROR_MOD_NOT_FOUND | ERROR_PROC_NOT_FOUND
            | ERROR_OLD_WIN_VERSION | ERROR_FILE_SYSTEM_VIRTUALIZATION_UNAVAILABLE
            | ERROR_FILE_SYSTEM_VIRTUALIZATION_PROVIDER_UNKNOWN | ERROR_FILE_SYSTEM_VIRTUALIZATION_BUSY
    ));
    if unavailable {
        return Err(Unavailable(format!("此位置投影不可用：{operation} 失败（{status:#010x}）")).into());
    }
    bail!("ProjFS {operation} 失败（{status:#010x}）")
}

struct Enumeration {
    entries: Vec<(Vec<u16>, PRJ_FILE_BASIC_INFO)>,
    cursor: usize,
    pattern: Option<Vec<u16>>,
}
struct Provider {
    api: &'static Api,
    base: PathBuf,
    base_id: Identity,
    directories: Mutex<BTreeMap<u128, Enumeration>>,
}

static ACTIVE: LazyLock<Mutex<BTreeMap<PathBuf, (Identity, Uuid)>>> = LazyLock::new(Mutex::default);

fn key(path: &Path) -> PathBuf {
    PathBuf::from(path.to_string_lossy().trim_start_matches(r"\\?\").replace('/', "\\"))
}

pub fn active(root: &Path, id: Uuid) -> bool {
    let registration = ACTIVE.lock().get(&key(root)).copied();
    registration.is_some_and(|(expected, instance)| instance == id && identity(root).ok() == Some(expected))
}

fn has_active_owner(path: &Path) -> bool {
    let path = key(path);
    let owner = ACTIVE.lock().iter().find(|(root, _)| path.starts_with(root)).map(|(root, pair)| (root.clone(), *pair));
    let Some((root, (expected, _))) = owner else { return false; };
    identity(&root).is_ok_and(|actual| actual == expected)
}

pub fn managed(path: &Path) -> bool {
    has_active_owner(path) && is_projfs_reparse_point(path).is_ok_and(|visible| visible)
}

pub fn unchanged(path: &Path) -> Result<bool> {
    if !has_active_owner(path) { return Ok(false); }
    let mut flags = 0;
    // SAFETY: no provider lock is held here; the query can trigger callbacks.
    let result = unsafe { (api()?.state)(wide(path).as_ptr(), &mut flags) };
    Ok(result >= 0 && flags & (PRJ_FILE_STATE_PLACEHOLDER | PRJ_FILE_STATE_HYDRATED_PLACEHOLDER) != 0
        && flags & (PRJ_FILE_STATE_DIRTY_PLACEHOLDER | PRJ_FILE_STATE_FULL | PRJ_FILE_STATE_TOMBSTONE) == 0)
}

pub struct Session {
    handle: Handle,
    provider: Box<Provider>,
    _callbacks: Box<PRJ_CALLBACKS>,
    root: PathBuf,
}
// SAFETY: ProjFS owns callback dispatch; the boxed allocations do not move and
// PrjStopVirtualizing drains callbacks before the owning Session releases them.
unsafe impl Send for Session {}

impl Session {
    pub fn open(base: &Path, root: &Path, id: Uuid, create: bool) -> Result<Self> {
        let api = api()?;
        let root_id = identity(root)?;
        let path = wide(root);
        let mut provider = Box::new(Provider { api, base: base.to_owned(), base_id: identity(base)?, directories: Mutex::default() });
        let callbacks = Box::new(PRJ_CALLBACKS {
            StartDirectoryEnumerationCallback: Some(begin), EndDirectoryEnumerationCallback: Some(end),
            GetDirectoryEnumerationCallback: Some(enumerate), GetPlaceholderInfoCallback: Some(placeholder),
            GetFileDataCallback: Some(read), ..Default::default()
        });
        let mut handle = null_mut();
        // SAFETY: callback storage is owned by Session until stop, GUID has the
        // same 16-byte representation used to compare the returned instance ID.
        unsafe {
            if create {
                let guid = std::mem::transmute::<[u8; 16], GUID>(*id.as_bytes());
                check("PrjMarkDirectoryAsPlaceholder", (api.mark)(path.as_ptr(), null(), null(), &guid))?;
            }
            // ProjFS can hide its tag from attribute queries. Start validates the root itself.
            ensure!(ordinary(&fs::symlink_metadata(root)?) || is_projfs_reparse_point(root)?, "投影根包含未知重解析点");
            check("PrjStartVirtualizing", (api.start)(
                path.as_ptr(), callbacks.as_ref(), std::ptr::from_mut(provider.as_mut()).cast(), null(), &mut handle,
            ))?;
            let session = Self { handle, provider, _callbacks: callbacks, root: key(root) };
            let mut info = PRJ_VIRTUALIZATION_INSTANCE_INFO::default();
            check("PrjGetVirtualizationInstanceInfo", (api.info)(handle, &mut info))?;
            ensure!(std::mem::transmute::<GUID, [u8; 16]>(info.InstanceID) == *id.as_bytes() && identity(root)? == root_id, "投影实例归属不符");
            ACTIVE.lock().insert(session.root.clone(), (root_id, id));
            Ok(session)
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        ACTIVE.lock().remove(&self.root);
        // SAFETY: this handle was returned by a successful start and is stopped exactly once.
        unsafe { (self.provider.api.stop)(self.handle) };
    }
}

fn error(code: u32) -> HRESULT { (0x8007_0000 | code) as i32 }
fn failure(reason: io::Error) -> HRESULT { error(reason.raw_os_error().unwrap_or(5) as u32) }

unsafe fn string(data: PCWSTR) -> Vec<u16> {
    if data.is_null() { return Vec::new(); }
    // SAFETY: the callback ABI supplies a NUL-terminated string valid until return.
    unsafe {
        let mut len = 0;
        while *data.add(len) != 0 { len += 1; }
        std::slice::from_raw_parts(data, len).to_vec()
    }
}

fn callback(data: *const PRJ_CALLBACK_DATA, action: impl FnOnce(&PRJ_CALLBACK_DATA, &Provider) -> std::result::Result<(), HRESULT>) -> HRESULT {
    // SAFETY: ProjFS invokes this only with the context supplied to start. The
    // references cannot escape the closure and remain live through shutdown.
    unsafe {
        let Some(data) = data.as_ref() else { return error(87); };
        let Some(provider) = data.InstanceContext.cast::<Provider>().as_ref() else { return error(87); };
        action(data, provider).err().unwrap_or(0)
    }
}

fn source(data: &PRJ_CALLBACK_DATA, provider: &Provider) -> std::result::Result<PathBuf, HRESULT> {
    if identity(&provider.base).ok() != Some(provider.base_id) { return Err(error(5)); }
    // SAFETY: FilePathName is borrowed for the callback duration.
    let relative = PathBuf::from(OsString::from_wide(&unsafe { string(data.FilePathName) }));
    let mut path = provider.base.clone();
    for part in relative.components() {
        let Component::Normal(name) = part else { return Err(error(5)); };
        let text = name.to_string_lossy();
        if text.contains([':', '~']) || text.ends_with([' ', '.']) || text.eq_ignore_ascii_case(".git") { return Err(error(5)); }
        path.push(name);
        if !ordinary(&fs::symlink_metadata(&path).map_err(failure)?) { return Err(error(5)); }
    }
    Ok(path)
}

fn basic(path: &Path) -> std::result::Result<PRJ_FILE_BASIC_INFO, HRESULT> {
    let meta = fs::symlink_metadata(path).map_err(failure)?;
    if !ordinary(&meta) { return Err(error(5)); }
    Ok(PRJ_FILE_BASIC_INFO {
        IsDirectory: meta.is_dir(), FileSize: meta.file_size() as i64, FileAttributes: meta.file_attributes(),
        CreationTime: meta.creation_time() as i64, LastAccessTime: meta.last_access_time() as i64,
        LastWriteTime: meta.last_write_time() as i64, ChangeTime: meta.last_write_time() as i64,
    })
}

fn enumeration_id(id: *const GUID) -> std::result::Result<u128, HRESULT> {
    // SAFETY: the system supplies a GUID for this enumeration, borrowed for the call.
    unsafe { id.as_ref().map(|guid| std::mem::transmute::<GUID, u128>(*guid)).ok_or(error(87)) }
}

unsafe extern "system" fn begin(data: *const PRJ_CALLBACK_DATA, id: *const GUID) -> HRESULT {
    callback(data, |data, provider| {
        let mut entries = Vec::new();
        for entry in fs::read_dir(source(data, provider)?).map_err(failure)? {
            let entry = entry.map_err(failure)?;
            entries.push((wide(entry.file_name()), basic(&entry.path())?));
        }
        // SAFETY: the wide names include trailing NULs and are not mutated by ProjFS.
        entries.sort_by(|a, b| unsafe { (provider.api.compare)(a.0.as_ptr(), b.0.as_ptr()).cmp(&0) });
        provider.directories.lock().insert(enumeration_id(id)?, Enumeration { entries, cursor: 0, pattern: None });
        Ok(())
    })
}

unsafe extern "system" fn end(data: *const PRJ_CALLBACK_DATA, id: *const GUID) -> HRESULT {
    callback(data, |_, provider| { provider.directories.lock().remove(&enumeration_id(id)?); Ok(()) })
}

unsafe extern "system" fn enumerate(data: *const PRJ_CALLBACK_DATA, id: *const GUID, pattern: PCWSTR, buffer: Buffer) -> HRESULT {
    callback(data, |data, provider| {
        let mut directories = provider.directories.lock();
        let enumeration = directories.get_mut(&enumeration_id(id)?).ok_or(error(87))?;
        if data.Flags & PRJ_CB_DATA_FLAG_ENUM_RESTART_SCAN != 0 {
            enumeration.cursor = 0;
            enumeration.pattern = None;
        }
        if !pattern.is_null() && enumeration.pattern.is_none() {
            // SAFETY: pattern is borrowed for this callback and copied before returning.
            let mut value = unsafe { string(pattern) };
            if !value.is_empty() {
                value.push(0);
                enumeration.pattern = Some(value);
            }
        }
        let mut filled = false;
        while let Some((name, info)) = enumeration.entries.get(enumeration.cursor) {
            // SAFETY: enumeration owns these wide strings and basic information; the
            // destination buffer belongs to the active ProjFS request.
            let matches = enumeration.pattern.as_ref().is_none_or(|p| unsafe { (provider.api.matches)(name.as_ptr(), p.as_ptr()) });
            if matches {
                let result = unsafe { (provider.api.fill)(name.as_ptr(), info, buffer) };
                if filled && result == error(ERROR_INSUFFICIENT_BUFFER) { break; }
                if result < 0 { return Err(result); }
                filled = true;
            }
            enumeration.cursor += 1;
            if filled && data.Flags & PRJ_CB_DATA_FLAG_ENUM_RETURN_SINGLE_ENTRY != 0 { break; }
        }
        Ok(())
    })
}

unsafe extern "system" fn placeholder(data: *const PRJ_CALLBACK_DATA) -> HRESULT {
    callback(data, |data, provider| {
        let info = PRJ_PLACEHOLDER_INFO { FileBasicInfo: basic(&source(data, provider)?)?, ..Default::default() };
        // SAFETY: info is fully initialized and the path is from the live callback.
        let result = unsafe { (provider.api.placeholder)(data.NamespaceVirtualizationContext, data.FilePathName, &info, size_of::<PRJ_PLACEHOLDER_INFO>() as u32) };
        if result < 0 { return Err(result); }
        Ok(())
    })
}

unsafe extern "system" fn read(data: *const PRJ_CALLBACK_DATA, offset: u64, length: u32) -> HRESULT {
    callback(data, |data, provider| {
        if length == 0 { return Ok(()); }
        let mut file = fs::File::options().read(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(source(data, provider)?).map_err(failure)?;
        if !ordinary(&file.metadata().map_err(failure)?) { return Err(error(5)); }
        file.seek(SeekFrom::Start(offset)).map_err(failure)?;
        let size = length.min(1024 * 1024);
        let context = data.NamespaceVirtualizationContext;
        // SAFETY: allocate and free via the same provider; the slice is bounded
        // by the allocation, and write synchronously consumes the initialized bytes.
        unsafe {
            let buffer = (provider.api.allocate)(context, size as usize);
            if buffer.is_null() { return Err(error(14)); }
            buffer.cast::<u8>().write_bytes(0, size as usize);
            let result = (|| {
                let mut done = 0;
                while done < length {
                    let count = size.min(length - done);
                    let bytes = std::slice::from_raw_parts_mut(buffer.cast::<u8>(), count as usize);
                    file.read_exact(bytes).map_err(failure)?;
                    let position = offset.checked_add(u64::from(done)).ok_or(error(87))?;
                    let status = (provider.api.write)(context, &data.DataStreamId, buffer, position, count);
                    if status < 0 { return Err(status); }
                    done += count;
                }
                Ok(())
            })();
            (provider.api.free)(buffer);
            result
        }
    })
}
