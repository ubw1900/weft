use super::*;
use nix::{errno::Errno, sys::signal::killpg, unistd::Pid};
use std::{
    net::{IpAddr, SocketAddr},
    os::unix::{fs::MetadataExt as _, process::CommandExt as _},
    process::{Child, Command, Stdio},
};

pub(super) struct Process {
    child: Mutex<Option<Child>>,
    root: PathBuf,
    pub pid: u32,
}

fn lsof() -> Option<&'static Path> {
    ["/usr/sbin/lsof", "/usr/bin/lsof", "/sbin/lsof", "/bin/lsof"].into_iter().map(Path::new).find(|path| {
        fs::metadata(path).is_ok_and(|file| file.is_file() && file.uid() == 0 && file.mode() & 0o022 == 0 && file.mode() & 0o111 != 0)
    })
}

pub(super) fn available() -> bool { lsof().is_some() }

impl Process {
    pub fn spawn(root: &Path, command: &str) -> Result<Self> {
        ensure!(available(), "需要系统安装的 lsof 才能核对预览服务归属");
        let root = root.canonicalize()?;
        // process_group(0) isolates the supervisor before exec, so PID 0 targets
        // only its own group. The reader sees EOF even if the editor crashes.
        // Pass the approved command as a separate argument, never as supervisor code.
        let supervisor = r#"
            exec 3<&0
            (read -r stop <&3; kill -KILL 0) &
            exec 3<&-
            /bin/sh -c "$1" </dev/null
            kill -KILL 0
        "#;
        let child = Command::new("/bin/sh")
            .args(["-c", supervisor, "weft-preview", command])
            .process_group(0)
            .current_dir(&root)
            .env_clear().envs(checks::preview_environment())
            .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null())
            .spawn().context("无法启动受管预览")?;
        Ok(Self { pid: child.id(), child: Mutex::new(Some(child)), root })
    }

    pub fn active(&self) -> Result<bool> {
        let mut child = self.child.lock();
        let Some(child) = child.as_mut() else { return Ok(false) };
        Ok(child.try_wait()?.is_none())
    }

    pub fn stop(&self) -> Result<()> {
        let mut handle = self.child.lock();
        let Some(child) = handle.as_mut() else { return Ok(()) };
        drop(child.stdin.take());
        let group = Pid::from_raw(i32::try_from(self.pid)?);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if child.try_wait()?.is_some() {
                // Once reaped, the number may be reused. Only probe; never send a signal.
                match killpg(group, None) {
                    Err(Errno::ESRCH) => break,
                    Err(error) => return Err(error.into()),
                    Ok(()) => {}
                }
            }
            ensure!(Instant::now() < deadline, "未确认预览进程组已停止，保留工作区");
            std::thread::sleep(Duration::from_millis(25));
        }
        *handle = None;
        Ok(())
    }

    fn inspect(&self, args: &[&str]) -> Result<String> {
        let mut child = Command::new(lsof().context("缺少可信的 lsof")?)
            .args(["-nP", "-a", "-g", &self.pid.to_string(), "-Fpn"]).args(args)
            .current_dir("/").env_clear().env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while child.try_wait()?.is_none() {
            if Instant::now() >= deadline {
                child.kill()?;
                child.wait()?;
                bail!("核对预览进程超时");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = child.wait_with_output()?;
        ensure!(output.status.success() && output.stdout.len() <= 65536, "未能确认预览进程或监听端口，请检查服务是否就绪");
        Ok(String::from_utf8(output.stdout)?)
    }

    pub fn listeners(&self) -> Result<Vec<(IpAddr, u16, u32)>> {
        ensure!(self.active()?, "预览服务已停止");
        let output = self.inspect(&["-iTCP", "-sTCP:LISTEN"])?;
        let mut pid = None;
        let mut listeners = Vec::new();
        for field in output.lines() {
            if let Some(value) = field.strip_prefix('p') {
                pid = Some(value.parse::<u32>()?);
            } else if let Some(name) = field.strip_prefix('n') {
                let endpoint = name.strip_suffix(" (LISTEN)").unwrap_or(name).parse::<SocketAddr>()?;
                ensure!(endpoint.ip().is_loopback() && endpoint.port() != 0, "预览只能监听本机回环地址");
                listeners.push((endpoint.ip(), endpoint.port(), pid.context("缺少监听进程标识")?));
            }
        }
        let [(_, _, listener)] = listeners.as_slice() else { bail!("需要唯一的预览监听端口") };
        let directory = self.inspect(&["-p", &listener.to_string(), "-d", "cwd"])?;
        let mut directories = directory.lines().filter_map(|field| field.strip_prefix('n'));
        let cwd = directories.next().context("未找到预览工作目录")?;
        ensure!(directories.next().is_none() && directory.lines().any(|field| field.strip_prefix('p').and_then(|id| id.parse::<u32>().ok()) == Some(*listener)), "监听进程所属目录不明确");
        ensure!(Path::new(cwd).is_absolute() && Path::new(cwd).canonicalize()?.starts_with(&self.root), "预览进程不在成员工作区内");
        ensure!(self.active()?, "核对期间预览服务已停止");
        Ok(listeners)
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Err(error) = self.stop() { log::error!("停止协作预览失败：{error:#}"); }
    }
}
