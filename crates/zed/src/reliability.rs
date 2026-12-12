use gpui::App;
use std::time::Duration;
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};

pub fn init(cx: &mut App) {
    let executor = cx.background_executor().clone();
    let timer = executor.clone();
    executor
        .spawn(async move {
        let Some(pid) = sysinfo::get_current_pid().ok() else { return; };
        let refresh_kind = ProcessRefreshKind::nothing().with_memory();
        let mut system = System::new();
        let mut last_logged = None;
        loop {
            system.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), false, refresh_kind);
            if let Some(process) = system.process(pid) {
                let resident = process.memory();
                if last_logged.is_none_or(|last| resident.abs_diff(last) >= 64 * 1024 * 1024) {
                    log::info!("memory usage: resident {} MiB, virtual {} MiB", resident / (1024 * 1024), process.virtual_memory() / (1024 * 1024));
                    last_logged = Some(resident);
                }
            }
            timer.timer(Duration::from_secs(30)).await;
        }
    }).detach();
}
