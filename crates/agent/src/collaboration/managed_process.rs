use super::*;
use std::{
    io, mem::{size_of, size_of_val, zeroed}, net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::windows::{ffi::OsStrExt, io::{AsRawHandle, FromRawHandle, OwnedHandle}},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{ERROR_INSUFFICIENT_BUFFER, HANDLE},
    NetworkManagement::IpHelper::{GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCP6ROW_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER},
    Networking::WinSock::{AF_INET, AF_INET6},
    System::{JobObjects::*, Threading::*},
};

pub(super) struct Process {
    job: OwnedHandle,
    _shell: OwnedHandle,
    pub pid: u32,
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() { return Err(io::Error::last_os_error()); }
    // SAFETY: Each successful creation/open call transfers one distinct owned kernel handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

struct Attributes(LPPROC_THREAD_ATTRIBUTE_LIST);
impl Drop for Attributes {
    fn drop(&mut self) { unsafe { DeleteProcThreadAttributeList(self.0) }; }
}

fn shell_path() -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os("ProgramFiles")?).join("PowerShell\\7\\pwsh.exe");
    (path.is_absolute() && path.is_file()).then_some(path)
}

pub(super) fn available() -> bool { shell_path().is_some() }

fn command_environment() -> Vec<u16> {
    let mut environment = Vec::new();
    for (name, value) in checks::preview_environment() {
        environment.extend(name.encode_wide());
        environment.push(b'=' as u16);
        environment.extend(value.encode_wide());
        environment.push(0);
    }
    environment.push(0);
    environment
}

impl Process {
    pub fn spawn(root: &Path, command: &str) -> Result<Self> {
        ensure!(!command.contains('\0') && command.len() <= 8192, "命令不合法或过长");
        let executable = shell_path().context("需要安装在 Program Files 下的 PowerShell 7")?;
        let program: Vec<_> = executable.as_os_str().encode_wide().chain([0]).collect();
        let directory: Vec<_> = root.as_os_str().encode_wide().chain([0]).collect();
        let environment = command_environment();
        use base64::Engine as _;
        let bytes: Vec<_> = command.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        let mut line: Vec<_> = format!("pwsh.exe -NoProfile -NonInteractive -EncodedCommand {encoded}").encode_utf16().chain([0]).collect();
        // SAFETY: buffers, the job handle array and the attribute list outlive CreateProcessW.
        // No handle inheritance or breakaway is permitted. A failed assignment fails creation.
        unsafe {
            let job = owned(CreateJobObjectW(null(), null()))?;
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            check(SetInformationJobObject(job.as_raw_handle(), JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(), size_of_val(&limits) as u32))?;
            let mut size = 0;
            InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size);
            ensure!(size > 0, "无法创建进程属性列表");
            let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
            let handles = [job.as_raw_handle()];
            let pointer = buffer.as_mut_ptr().cast();
            check(InitializeProcThreadAttributeList(pointer, 1, 0, &mut size))?;
            let attributes = Attributes(pointer);
            check(UpdateProcThreadAttribute(attributes.0, 0, PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
                handles.as_ptr().cast(), size_of_val(&handles), null_mut(), null_mut()))?;
            let mut startup: STARTUPINFOEXW = zeroed();
            startup.StartupInfo.cb = size_of_val(&startup) as u32;
            startup.lpAttributeList = attributes.0;
            let mut info: PROCESS_INFORMATION = zeroed();
            check(CreateProcessW(program.as_ptr(), line.as_mut_ptr(), null(), null(), 0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
                environment.as_ptr().cast(), directory.as_ptr(), &startup.StartupInfo, &mut info))?;
            let shell = owned(info.hProcess)?;
            drop(owned(info.hThread)?);
            Ok(Self { job, _shell: shell, pid: info.dwProcessId })
        }
    }

    pub(super) fn active(&self) -> Result<bool> {
        // SAFETY: the handle remains owned and the accounting buffer has the requested layout.
        unsafe {
            let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = zeroed();
            check(QueryInformationJobObject(self.job.as_raw_handle(), JobObjectBasicAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(), size_of_val(&info) as u32, null_mut()))?;
            Ok(info.ActiveProcesses != 0)
        }
    }

    pub fn stop(&self) -> Result<()> {
        if self.active()? { check(unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) })?; }
        let until = Instant::now() + Duration::from_secs(5);
        while self.active()? {
            ensure!(Instant::now() < until, "进程停止未确认");
            std::thread::sleep(Duration::from_millis(25));
        }
        Ok(())
    }

    pub fn listeners(&self) -> Result<Vec<(IpAddr, u16, u32)>> {
        let mut result = Vec::new();
        for family in [AF_INET, AF_INET6] {
            let mut bytes = 0u32;
            let mut table = Vec::<u32>::new();
            for attempt in 0..3 {
                let ptr = if table.is_empty() { null_mut() } else { table.as_mut_ptr().cast() };
                let status = unsafe { GetExtendedTcpTable(ptr, &mut bytes, 0, family as u32, TCP_TABLE_OWNER_PID_LISTENER, 0) };
                if status == ERROR_INSUFFICIENT_BUFFER {
                    ensure!(attempt < 2 && bytes <= 64 * 1024 * 1024, "无法稳定获取监听表");
                    table.resize((bytes as usize).div_ceil(4), 0);
                    continue;
                }
                ensure!(status == 0, "无法查询本机监听端口：{status}");
                let count = *table.first().context("监听表为空")? as usize;
                let words = (if family == AF_INET { size_of::<MIB_TCPROW_OWNER_PID>() } else { size_of::<MIB_TCP6ROW_OWNER_PID>() }) / 4;
                let rows = table.get(1..).context("缺少监听表头")?;
                ensure!(count <= rows.len() / words, "监听表不完整");
                for chunk in rows.chunks_exact(words).take(count) {
                    // SAFETY: both table formats start with a DWORD followed by DWORD-aligned fixed-size records.
                    let (address, port, pid) = unsafe {
                        if family == AF_INET {
                            let row = &*chunk.as_ptr().cast::<MIB_TCPROW_OWNER_PID>();
                            (IpAddr::V4(Ipv4Addr::from(row.dwLocalAddr.to_ne_bytes())), row.dwLocalPort, row.dwOwningPid)
                        } else {
                            let row = &*chunk.as_ptr().cast::<MIB_TCP6ROW_OWNER_PID>();
                            (IpAddr::V6(Ipv6Addr::from(row.ucLocalAddr)), row.dwLocalPort, row.dwOwningPid)
                        }
                    };
                    let Ok(handle) = owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) }) else { continue };
                    let mut member = 0;
                    check(unsafe { IsProcessInJob(handle.as_raw_handle(), self.job.as_raw_handle(), &mut member) })?;
                    if member != 0 {
                        ensure!(address.is_loopback(), "预览只能监听本机回环地址");
                        result.push((address, u16::from_be(port as u16), pid));
                    }
                }
                break;
            }
        }
        Ok(result)
    }
}
