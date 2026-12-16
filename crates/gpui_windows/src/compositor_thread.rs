//! The Windows half of the compositor (see `gpui::WindowCompositor`): the vsync thread draws
//! each window's composited frames, and a raw input thread reads the mouse wheel, so lists keep
//! scrolling while the main thread is busy, as browsers do on their compositor thread.

use std::{
    ffi::c_void,
    sync::{
        Arc, Once, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::Result;
use gpui::{
    ScaledPixels, WheelSource, WindowBackgroundAppearance, WindowCompositor, point,
};
use gpui_util::ResultExt;
use parking_lot::Mutex;
use scheduler::Instant;
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::ScreenToClient,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Input::{
                GetRawInputData, HRAWINPUT, KeyboardAndMouse::*, RAWINPUT, RAWINPUTDEVICE,
                RAWINPUTHEADER, RID_INPUT, RIDEV_INPUTSINK, RIM_TYPEMOUSE,
                RegisterRawInputDevices,
            },
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

use crate::*;

/// `RAWMOUSE::usButtonFlags` bits for a vertical and a sideways wheel notch.
const RI_MOUSE_WHEEL: u16 = 0x0400;
const RI_MOUSE_HWHEEL: u16 = 0x0800;
const WHEEL_PAGESCROLL: u32 = u32::MAX;
const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
const HID_USAGE_GENERIC_MOUSE: u16 = 0x02;

/// Windows whose compositor draws off the main thread.
static TARGETS: Mutex<Vec<Weak<CompositorTarget>>> = Mutex::new(Vec::new());

/// What a window shares with the compositor's threads.
pub(crate) struct CompositorTarget {
    hwnd: SafeHwnd,
    pub(crate) renderer: Arc<Mutex<DirectXRenderer>>,
    compositor: Mutex<Option<Arc<WindowCompositor>>>,
    /// Mirrors the window's background appearance for frames drawn off the main thread.
    opaque: AtomicBool,
}

impl CompositorTarget {
    pub(crate) fn new(hwnd: HWND, renderer: DirectXRenderer) -> Arc<Self> {
        Arc::new(Self {
            hwnd: hwnd.into(),
            renderer: Arc::new(Mutex::new(renderer)),
            compositor: Mutex::new(None),
            opaque: AtomicBool::new(true),
        })
    }

    pub(crate) fn set_compositor(self: &Arc<Self>, compositor: Arc<WindowCompositor>) {
        *self.compositor.lock() = Some(compositor);
        let mut targets = TARGETS.lock();
        targets.retain(|target| target.strong_count() > 0);
        targets.push(Arc::downgrade(self));
        drop(targets);
        start_raw_input_thread();
    }

    pub(crate) fn compositor(&self) -> Option<Arc<WindowCompositor>> {
        self.compositor.lock().clone()
    }

    pub(crate) fn set_opaque(&self, opaque: bool) {
        self.opaque.store(opaque, Ordering::Relaxed);
    }

    /// Draws a frame if the compositor's scroll or animations changed it.
    fn tick(&self, now: Instant) {
        let Some(compositor) = self.compositor() else {
            return;
        };
        if !compositor.tick(now) {
            return;
        }
        // The main thread is drawing or resizing; its frame includes the compositor's shift,
        // or the compositor tries again at the next vsync.
        let Some(mut renderer) = self.renderer.try_lock() else {
            compositor.renderer_busy();
            return;
        };
        let appearance = if self.opaque.load(Ordering::Relaxed) {
            WindowBackgroundAppearance::Opaque
        } else {
            WindowBackgroundAppearance::Transparent
        };
        let partial_viewport = renderer.can_present_dirty(appearance).then(|| renderer.size());
        // Pin tiles before draw snapshots the commit, not just when the renderer looks them up.
        let atlas = renderer.sprite_atlas();
        let _frame = atlas.begin_compositor_frame();
        compositor.draw(now, partial_viewport, |scene, damage| {
            renderer
                .draw_dirty(scene, appearance, damage)
                .log_err()
                == Some(true)
        });
    }
}

/// Draws the due frames of every visible composited window; called on each vsync.
pub(crate) fn tick_compositors(now: Instant) {
    let targets: Vec<Arc<CompositorTarget>> =
        TARGETS.lock().iter().filter_map(Weak::upgrade).collect();
    for target in targets {
        let hwnd = target.hwnd.as_raw();
        if is_window_presentable(hwnd) {
            target.tick(now);
        }
    }
}

fn target_for(hwnd: HWND) -> Option<Arc<CompositorTarget>> {
    TARGETS
        .lock()
        .iter()
        .filter_map(Weak::upgrade)
        .find(|target| target.hwnd.as_raw() == hwnd)
}

fn start_raw_input_thread() {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        std::thread::Builder::new()
            .name("CompositorInput".to_owned())
            .spawn(|| {
                if let Err(error) = run_raw_input() {
                    log::error!("合成器原始输入线程退出: {error:?}");
                }
            })
            .log_err();
    });
}

/// Receives raw mouse input on a message-only window, so wheel notches reach the compositor
/// without waiting for the main thread's message loop.
fn run_raw_input() -> Result<()> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class_name = w!("GpuiCompositorInput");
        let class = WNDCLASSW {
            lpfnWndProc: Some(raw_input_proc),
            hInstance: instance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class_name,
            w!(""),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance.into()),
            None,
        )?;
        // Input sink: a message-only window is never in the foreground.
        let device = RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_GENERIC,
            usUsage: HID_USAGE_GENERIC_MOUSE,
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        };
        RegisterRawInputDevices(&[device], size_of::<RAWINPUTDEVICE>() as u32)?;
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            DispatchMessageW(&message);
        }
    }
    Ok(())
}

unsafe extern "system" fn raw_input_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_INPUT {
        handle_raw_input(lparam);
    }
    // `WM_INPUT` must reach `DefWindowProcW`, which frees the input.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn handle_raw_input(lparam: LPARAM) {
    let mut input = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    let read = unsafe {
        GetRawInputData(
            HRAWINPUT(lparam.0 as *mut c_void),
            RID_INPUT,
            Some(&mut input as *mut RAWINPUT as *mut c_void),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if read == u32::MAX || input.header.dwType != RIM_TYPEMOUSE.0 {
        return;
    }
    let (button_flags, button_data) = unsafe {
        let buttons = input.data.mouse.Anonymous.Anonymous;
        (buttons.usButtonFlags, buttons.usButtonData)
    };
    // A tilted wheel and Shift with the wheel scroll sideways; the main thread handles other
    // modified wheels, which zoom and the like.
    let tilted = button_flags & RI_MOUSE_HWHEEL != 0;
    if button_flags & (RI_MOUSE_WHEEL | RI_MOUSE_HWHEEL) == 0 {
        return;
    }
    let Some(shift) = wheel_modifiers() else {
        return;
    };
    if tilted && shift {
        return;
    }
    let horizontal = tilted || shift;
    let lines = if tilted {
        Some(wheel_scroll_chars())
    } else {
        wheel_scroll_lines()
    };
    let Some(lines) = lines else {
        return;
    };
    // Tilting right is positive; the compositor takes positive as towards the left.
    let delta = if tilted {
        (button_data as i16).saturating_neg()
    } else {
        button_data as i16
    };
    let mut cursor = POINT::default();
    if unsafe { GetCursorPos(&mut cursor) }.is_err() {
        return;
    }
    let window = unsafe { GetAncestor(WindowFromPoint(cursor), GA_ROOT) };
    let Some(compositor) = target_for(window).and_then(|target| target.compositor()) else {
        return;
    };
    if !unsafe { ScreenToClient(window, &mut cursor) }.as_bool() {
        return;
    }
    compositor.wheel(
        WheelSource::Raw,
        point(ScaledPixels(cursor.x as f32), ScaledPixels(cursor.y as f32)),
        delta,
        horizontal,
        lines,
    );
}

/// Whether Shift is the only modifier held, or `None` with any other.
fn wheel_modifiers() -> Option<bool> {
    let pressed = |key: VIRTUAL_KEY| unsafe { GetAsyncKeyState(key.0 as i32) } < 0;
    if [VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN].into_iter().any(pressed) {
        return None;
    }
    Some(pressed(VK_SHIFT))
}

/// Characters per sideways wheel notch.
fn wheel_scroll_chars() -> f32 {
    let mut chars = 3u32;
    unsafe {
        SystemParametersInfoW(
            SPI_GETWHEELSCROLLCHARS,
            0,
            Some(&mut chars as *mut u32 as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .log_err();
    chars as f32
}

/// Lines per wheel notch, or `None` when a notch scrolls a page.
fn wheel_scroll_lines() -> Option<f32> {
    let mut lines = 3u32;
    unsafe {
        SystemParametersInfoW(
            SPI_GETWHEELSCROLLLINES,
            0,
            Some(&mut lines as *mut u32 as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .log_err();
    (lines != WHEEL_PAGESCROLL).then_some(lines as f32)
}
