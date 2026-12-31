use std::{
    ops::Range,
    slice,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result};
use gpui_util::ResultExt;
use scheduler::Instant;
use smallvec::SmallVec;
use windows::{
    Win32::{
        Foundation::{HWND, POINT, RECT, S_OK},
        Graphics::{
            Direct3D::*,
            Direct3D11::*,
            DirectComposition::*,
            Dxgi::{Common::*, *},
        },
    },
    core::{HSTRING, Interface},
};

use crate::FontRenderingParams;
use crate::directx_atlas::DirectXAtlas;
use crate::directx_devices::{DeviceContextLock, DirectXDevices, try_to_recover_from_device_lost};
use crate::directx_renderer::shader_resources::{RawShaderBytes, ShaderModule, ShaderTarget};
use gpui::*;

const RENDER_TARGET_FORMAT: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;
const MAX_INSTANCE_BUFFER_SIZE: usize = 256 * 1024 * 1024;

/// Renders GPUI scenes into a window using Direct3D 11.
pub struct D3D11Renderer {
    hwnd: HWND,
    atlas: Arc<DirectXAtlas>,
    devices: Option<DirectXRendererDevices>,
    resources: Option<DirectXResources>,
    globals: DirectXGlobalElements,
    pipelines: DirectXRenderPipelines,
    direct_composition: Option<DirectComposition>,
    font_rendering_params: FontRenderingParams,
    invalidate_devices: Arc<AtomicBool>,

    width: u32,
    height: u32,

    /// Whether we want to skip drwaing due to device lost events.
    ///
    /// In that case we want to discard the first frame that we draw as we got reset in the middle of a frame
    /// meaning we lost all the allocated gpu textures and scene resources.
    skip_draws: bool,
    /// Whether at least one full frame has been presented to the current swap chain.
    /// DXGI `Present1` with dirty rectangles requires a previously presented front buffer.
    has_presented_frame: bool,
    last_background_appearance: Option<WindowBackgroundAppearance>,

    /// Atlas texture views of the scene being drawn, looked up before taking the device context:
    /// glyph rasterization takes it while holding the atlas lock.
    texture_views: Vec<(AtlasTextureId, [Option<ID3D11ShaderResourceView>; 1])>,
    path_buffers: PathBuffers,
    /// Scratch scene reused when filtering an unfiltered main-thread scene to a dirty rectangle.
    filtered_scene: Option<Scene>,
}

// The compositor thread draws with the renderer behind a mutex. Its COM objects are free-threaded,
// with the immediate context guarded by `DeviceContextLock`, and the HWND is only an identifier.
unsafe impl Send for D3D11Renderer {}

/// Direct3D objects
#[derive(Clone)]
pub(crate) struct DirectXRendererDevices {
    pub(crate) adapter: IDXGIAdapter1,
    pub(crate) dxgi_factory: IDXGIFactory6,
    pub(crate) device: ID3D11Device,
    pub(crate) device_context: ID3D11DeviceContext,
    device_context1: Option<ID3D11DeviceContext1>,
    dxgi_device: Option<IDXGIDevice>,
    annotation: Option<ID3DUserDefinedAnnotation>,
}

struct DirectXResources {
    // Direct3D rendering objects
    swap_chain: IDXGISwapChain1,
    render_target: Option<ID3D11Texture2D>,
    render_target_view: Option<ID3D11RenderTargetView>,
    depth_stencil_texture: ID3D11Texture2D,
    depth_stencil_view: Option<ID3D11DepthStencilView>,

    // Cached viewport
    viewport: D3D11_VIEWPORT,
}

struct DirectXRenderPipelines {
    shadow_pipeline: PipelineState<Shadow>,
    quad_pipeline: PipelineState<Quad>,
    opaque_quad_pipeline: OpaqueQuadPipeline,
    path_tile_pipeline: PipelineState<PathTile>,
    path_curves: StructuredBuffer<PathCurve>,
    path_paints: StructuredBuffer<PathPaint>,
    underline_pipeline: PipelineState<Underline>,
    mono_sprites: PipelineState<MonochromeSprite>,
    subpixel_sprites: PipelineState<SubpixelSprite>,
    poly_sprites: PipelineState<PolychromeSprite>,
}

struct DirectXGlobalElements {
    global_params_buffer: Option<ID3D11Buffer>,
    batch_params_buffer: Option<ID3D11Buffer>,
    sampler: Option<ID3D11SamplerState>,
}

struct Annotation<'a>(&'a ID3DUserDefinedAnnotation);

impl<'a> Annotation<'a> {
    fn new(annotation: &'a ID3DUserDefinedAnnotation, label: HSTRING) -> Self {
        unsafe { annotation.BeginEvent(&label) };
        Self(annotation)
    }
}

impl Drop for Annotation<'_> {
    fn drop(&mut self) {
        unsafe { self.0.EndEvent() };
    }
}

struct DirectComposition {
    comp_device: IDCompositionDevice,
    comp_target: IDCompositionTarget,
    comp_visual: IDCompositionVisual,
}

impl DirectXRendererDevices {
    pub(crate) fn new(
        directx_devices: &DirectXDevices,
        disable_direct_composition: bool,
    ) -> Result<Self> {
        let DirectXDevices {
            adapter,
            dxgi_factory,
            device,
            device_context,
        } = directx_devices;
        let dxgi_device = if disable_direct_composition {
            None
        } else {
            Some(device.cast().context("创建 DXGI 设备")?)
        };
        let annotation = device_context.cast().ok();
        let device_context1 = device_context.cast().ok();

        Ok(Self {
            adapter: adapter.clone(),
            dxgi_factory: dxgi_factory.clone(),
            device: device.clone(),
            device_context: device_context.clone(),
            device_context1,
            dxgi_device,
            annotation,
        })
    }
}

#[derive(Clone, Copy)]
struct ResolvedScrollBlit {
    rect: RECT,
    offset: POINT,
}

struct ResolvedDamage {
    dirty_rects: SmallVec<[RECT; 8]>,
    scroll: Option<ResolvedScrollBlit>,
}

fn rect_intersects(a: RECT, b: RECT) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

fn bounds_intersects_rect(bounds: Bounds<ScaledPixels>, rect: RECT) -> bool {
    if bounds.is_empty() {
        return false;
    }
    let left = bounds.origin.x.0;
    let top = bounds.origin.y.0;
    let right = left + bounds.size.width.0;
    let bottom = top + bounds.size.height.0;
    left < rect.right as f32
        && right > rect.left as f32
        && top < rect.bottom as f32
        && bottom > rect.top as f32
}

fn transformed_sprite_bounds(
    bounds: Bounds<ScaledPixels>,
    matrix: TransformationMatrix,
) -> Bounds<ScaledPixels> {
    if matrix == TransformationMatrix::unit() {
        return bounds;
    }
    let corners = [
        bounds.origin,
        bounds.bottom_right(),
        point(bounds.right(), bounds.top()),
        point(bounds.left(), bounds.bottom()),
    ];
    let [[a, b], [c, d]] = matrix.rotation_scale;
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for corner in corners {
        let x = a * corner.x.0 + b * corner.y.0 + matrix.translation[0];
        let y = c * corner.x.0 + d * corner.y.0 + matrix.translation[1];
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    Bounds {
        origin: point(ScaledPixels(min_x), ScaledPixels(min_y)),
        size: Size {
            width: ScaledPixels(max_x - min_x),
            height: ScaledPixels(max_y - min_y),
        },
    }
}

fn intersecting_subrange<T>(
    items: &[T],
    range: Range<usize>,
    rect: RECT,
    mut bounds_of: impl FnMut(&T) -> Bounds<ScaledPixels>,
) -> Option<Range<usize>> {
    let slice = &items[range.clone()];
    let first = slice
        .iter()
        .position(|item| bounds_intersects_rect(bounds_of(item), rect))?;
    let last = slice
        .iter()
        .rposition(|item| bounds_intersects_rect(bounds_of(item), rect))?;
    Some((range.start + first)..(range.start + last + 1))
}

fn subtract_rect(rect: RECT, cut: RECT, out: &mut SmallVec<[RECT; 8]>) {
    if !rect_intersects(rect, cut) {
        out.push(rect);
        return;
    }
    let ix_left = rect.left.max(cut.left);
    let ix_top = rect.top.max(cut.top);
    let ix_right = rect.right.min(cut.right);
    let ix_bottom = rect.bottom.min(cut.bottom);
    if rect.top < ix_top {
        out.push(RECT {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: ix_top,
        });
    }
    if ix_bottom < rect.bottom {
        out.push(RECT {
            left: rect.left,
            top: ix_bottom,
            right: rect.right,
            bottom: rect.bottom,
        });
    }
    if rect.left < ix_left {
        out.push(RECT {
            left: rect.left,
            top: ix_top,
            right: ix_left,
            bottom: ix_bottom,
        });
    }
    if ix_right < rect.right {
        out.push(RECT {
            left: ix_right,
            top: ix_top,
            right: rect.right,
            bottom: ix_bottom,
        });
    }
}

impl D3D11Renderer {
    pub(crate) fn new(
        hwnd: HWND,
        directx_devices: &DirectXDevices,
        disable_direct_composition: bool,
        font_rendering_params: FontRenderingParams,
        invalidate_devices: Arc<AtomicBool>,
    ) -> Result<Self> {
        if disable_direct_composition {
            log::info!("Direct Composition 已禁用。");
        }

        let devices = DirectXRendererDevices::new(directx_devices, disable_direct_composition)
            .context("创建 DirectX 设备")?;
        let atlas = Arc::new(DirectXAtlas::new(&devices.device, &devices.device_context));

        let resources = DirectXResources::new(&devices, 1, 1, hwnd, disable_direct_composition)
            .context("创建 DirectX 资源")?;
        let globals = DirectXGlobalElements::new(&devices.device)
            .context("创建 DirectX 全局元素")?;
        let pipelines = DirectXRenderPipelines::new(&devices.device)
            .context("创建 DirectX 渲染管线")?;

        let direct_composition = if disable_direct_composition {
            None
        } else {
            let composition = DirectComposition::new(devices.dxgi_device.as_ref().unwrap(), hwnd)
                .context("创建 DirectComposition")?;
            composition
                .set_swap_chain(&resources.swap_chain)
                .context("为 DirectComposition 设置交换链")?;
            Some(composition)
        };

        Ok(Self {
            hwnd,
            atlas,
            devices: Some(devices),
            resources: Some(resources),
            globals,
            pipelines,
            direct_composition,
            font_rendering_params,
            invalidate_devices,
            width: 1,
            height: 1,
            skip_draws: false,
            has_presented_frame: false,
            last_background_appearance: None,
            texture_views: Vec::new(),
            path_buffers: PathBuffers::default(),
            filtered_scene: None,
        })
    }

    /// Returns the atlas used to store sprites for this renderer.
    pub fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.atlas.clone()
    }

    fn can_present_dirty(&self, background_appearance: WindowBackgroundAppearance) -> bool {
        self.has_presented_frame
            && self.last_background_appearance.is_some_and(|last| {
                (last == WindowBackgroundAppearance::Opaque)
                    == (background_appearance == WindowBackgroundAppearance::Opaque)
            })
            && self
                .devices
                .as_ref()
                .and_then(|devices| devices.device_context1.as_ref())
                .is_some()
    }

    fn resolve_damage(
        &self,
        damage: Option<&PresentDamage>,
        background_appearance: WindowBackgroundAppearance,
        dilate_and_threshold: bool,
    ) -> Option<ResolvedDamage> {
        if !self.can_present_dirty(background_appearance) {
            return None;
        }
        let damage = damage?;
        let width = self.width as i32;
        let height = self.height as i32;
        if width <= 0 || height <= 0 {
            return None;
        }

        let mut disjoint = SmallVec::<[RECT; 8]>::new();
        let mut pending = SmallVec::<[RECT; 8]>::new();
        for &raw_bounds in &damage.dirty_rects {
            if raw_bounds.is_empty() {
                continue;
            }
            let bounds = if dilate_and_threshold {
                raw_bounds.dilate(ScaledPixels(1.))
            } else {
                raw_bounds
            };
            let snapped = RECT {
                left: (bounds.origin.x.0.floor() as i32).clamp(0, width),
                top: (bounds.origin.y.0.floor() as i32).clamp(0, height),
                right: ((bounds.origin.x.0 + bounds.size.width.0).ceil() as i32).clamp(0, width),
                bottom: ((bounds.origin.y.0 + bounds.size.height.0).ceil() as i32)
                    .clamp(0, height),
            };
            if snapped.left >= snapped.right || snapped.top >= snapped.bottom {
                continue;
            }
            pending.clear();
            pending.push(snapped);
            for &existing in &disjoint {
                let mut next = SmallVec::<[RECT; 8]>::new();
                for piece in pending.drain(..) {
                    subtract_rect(piece, existing, &mut next);
                }
                pending = next;
                if pending.is_empty() {
                    break;
                }
            }
            disjoint.extend(pending.drain(..));
            // A compositor scene already excludes primitives outside its dirty rects.
            // Expanding the clear there would erase pixels we can no longer redraw.
            if dilate_and_threshold && disjoint.len() > 16 {
                let mut union = disjoint[0];
                for other in &disjoint[1..] {
                    union.left = union.left.min(other.left);
                    union.top = union.top.min(other.top);
                    union.right = union.right.max(other.right);
                    union.bottom = union.bottom.max(other.bottom);
                }
                disjoint.clear();
                disjoint.push(union);
            }
        }

        if disjoint.is_empty() {
            return None;
        }
        if disjoint.len() == 1
            && disjoint[0].left == 0
            && disjoint[0].top == 0
            && disjoint[0].right == width
            && disjoint[0].bottom == height
        {
            return None;
        }
        if dilate_and_threshold {
            let dirty_area: u64 = disjoint
                .iter()
                .map(|rect| (rect.right - rect.left) as u64 * (rect.bottom - rect.top) as u64)
                .sum();
            let total_area = self.width as u64 * self.height as u64;
            if dirty_area * 4 >= total_area * 3 {
                return None;
            }
        }

        let scroll = match damage.scroll {
            Some(scroll) => {
                let dx = scroll.offset.x.0.round() as i32;
                let dy = scroll.offset.y.0.round() as i32;
                if dx == 0 && dy == 0 {
                    return None;
                }
                let rect = RECT {
                    left: scroll.rect.origin.x.0.round() as i32,
                    top: scroll.rect.origin.y.0.round() as i32,
                    right: (scroll.rect.origin.x.0 + scroll.rect.size.width.0).round() as i32,
                    bottom: (scroll.rect.origin.y.0 + scroll.rect.size.height.0).round() as i32,
                };
                if rect.left < 0
                    || rect.top < 0
                    || rect.right > width
                    || rect.bottom > height
                    || rect.left >= rect.right
                    || rect.top >= rect.bottom
                {
                    return None;
                }
                let src_left = rect.left - dx;
                let src_top = rect.top - dy;
                let src_right = rect.right - dx;
                let src_bottom = rect.bottom - dy;
                if src_left < 0 || src_top < 0 || src_right > width || src_bottom > height {
                    return None;
                }
                Some(ResolvedScrollBlit {
                    rect,
                    offset: POINT { x: dx, y: dy },
                })
            }
            None => None,
        };

        Some(ResolvedDamage {
            dirty_rects: disjoint,
            scroll,
        })
    }

    fn pre_draw(
        &self,
        clear_color: &[f32; 4],
        depth_scale: f32,
        damage: Option<&ResolvedDamage>,
    ) -> Result<()> {
        let resources = self.resources.as_ref().expect("资源缺失");
        let devices = self.devices.as_ref().expect("设备缺失");
        let device_context = &devices.device_context;
        update_buffer(
            device_context,
            self.globals.global_params_buffer.as_ref().unwrap(),
            &[GlobalParams {
                gamma_ratios: self.font_rendering_params.gamma_ratios,
                viewport_size: [resources.viewport.Width, resources.viewport.Height],
                grayscale_enhanced_contrast: self.font_rendering_params.grayscale_enhanced_contrast,
                subpixel_enhanced_contrast: self.font_rendering_params.subpixel_enhanced_contrast,
                is_bgr: self.font_rendering_params.is_bgr as u32,
                depth_scale,
                _pad: [0; 2],
            }],
        )?;
        let render_target_view = resources
            .render_target_view
            .as_ref()
            .context("缺少渲染目标视图")?;
        let depth_stencil_view = resources
            .depth_stencil_view
            .as_ref()
            .context("missing depth stencil view")?;
        unsafe {
            if let Some(damage) = damage {
                let context1 = devices.device_context1.as_ref().context("缺少设备上下文1")?;
                context1.ClearView(render_target_view, clear_color, Some(&damage.dirty_rects));
            } else {
                device_context.ClearRenderTargetView(render_target_view, clear_color);
            }
            // Keep full-surface Fast Depth Clear so `DiscardView` + partial `ClearView` on DSV
            // cannot leave stale Hi-Z tiles along dirty-rect boundaries.
            device_context.ClearDepthStencilView(
                depth_stencil_view,
                D3D11_CLEAR_DEPTH.0,
                0.0,
                0,
            );
            device_context.OMSetRenderTargets(
                Some(slice::from_ref(&resources.render_target_view)),
                resources.depth_stencil_view.as_ref(),
            );
            device_context.RSSetViewports(Some(slice::from_ref(&resources.viewport)));
            device_context
                .VSSetConstantBuffers(0, Some(slice::from_ref(&self.globals.global_params_buffer)));
            device_context
                .VSSetConstantBuffers(1, Some(slice::from_ref(&self.globals.batch_params_buffer)));
            device_context
                .PSSetConstantBuffers(0, Some(slice::from_ref(&self.globals.global_params_buffer)));
        }
        Ok(())
    }

    fn discard_depth_buffer(&self) -> Option<()> {
        let context1 = self.devices.as_ref()?.device_context1.as_ref()?;
        let depth_stencil_view = self.resources.as_ref()?.depth_stencil_view.as_ref()?;
        unsafe { context1.DiscardView(depth_stencil_view) };
        Some(())
    }

    #[inline]
    fn present(&mut self, damage: Option<&ResolvedDamage>) -> Result<bool> {
        let swap_chain = &self.resources.as_ref().expect("资源缺失").swap_chain;
        let result = unsafe {
            if let Some(damage) = damage {
                let mut dirty_rects = damage.dirty_rects.clone();
                let mut scroll_rect = damage.scroll.map(|scroll| scroll.rect);
                let mut scroll_offset = damage.scroll.map(|scroll| scroll.offset);
                let parameters = DXGI_PRESENT_PARAMETERS {
                    DirtyRectsCount: dirty_rects.len() as u32,
                    pDirtyRects: dirty_rects.as_mut_ptr(),
                    pScrollRect: scroll_rect
                        .as_mut()
                        .map_or(std::ptr::null_mut(), |rect| rect as *mut RECT),
                    pScrollOffset: scroll_offset
                        .as_mut()
                        .map_or(std::ptr::null_mut(), |offset| offset as *mut POINT),
                };
                swap_chain.Present1(0, DXGI_PRESENT(0), &parameters)
            } else {
                swap_chain.Present(0, DXGI_PRESENT(0))
            }
        };
        result.ok().context("呈现交换链失败")?;
        Ok(result == S_OK)
    }

    pub(crate) fn handle_device_lost(&mut self, directx_devices: &DirectXDevices) -> Result<()> {
        try_to_recover_from_device_lost(|| {
            self.handle_device_lost_impl(directx_devices)
                .context("D3D11Renderer 正在处理设备丢失")
        })
    }

    fn handle_device_lost_impl(&mut self, directx_devices: &DirectXDevices) -> Result<()> {
        let disable_direct_composition = self.direct_composition.is_none();

        unsafe {
            #[cfg(debug_assertions)]
            if let Some(devices) = &self.devices {
                report_live_objects(&devices.device)
                    .context("设备丢失后报告活动对象失败")
                    .log_err();
            }

            self.resources.take();
            if let Some(devices) = &self.devices {
                devices.device_context.OMSetRenderTargets(None, None);
                devices.device_context.ClearState();
                devices.device_context.Flush();
                #[cfg(debug_assertions)]
                report_live_objects(&devices.device)
                    .context("设备丢失后报告活动对象失败")
                    .log_err();
            }

            self.direct_composition.take();
            self.devices.take();
        }

        let devices = DirectXRendererDevices::new(directx_devices, disable_direct_composition)
            .context("重建 DirectX 设备")?;
        let resources = DirectXResources::new(
            &devices,
            self.width,
            self.height,
            self.hwnd,
            disable_direct_composition,
        )
        .context("创建 DirectX 资源")?;
        let globals = DirectXGlobalElements::new(&devices.device)
            .context("创建 DirectXGlobalElements")?;
        let pipelines = DirectXRenderPipelines::new(&devices.device)
            .context("创建 DirectXRenderPipelines")?;

        let direct_composition = if disable_direct_composition {
            None
        } else {
            let composition =
                DirectComposition::new(devices.dxgi_device.as_ref().unwrap(), self.hwnd)?;
            composition.set_swap_chain(&resources.swap_chain)?;
            Some(composition)
        };

        self.atlas
            .handle_device_lost(&devices.device, &devices.device_context);

        unsafe {
            devices.device_context.OMSetRenderTargets(
                Some(slice::from_ref(&resources.render_target_view)),
                resources.depth_stencil_view.as_ref(),
            );
        }
        self.devices = Some(devices);
        self.resources = Some(resources);
        self.globals = globals;
        self.pipelines = pipelines;
        self.direct_composition = direct_composition;
        self.skip_draws = true;
        self.has_presented_frame = false;
        self.last_background_appearance = None;
        Ok(())
    }

    /// Renders a full scene, unless drawing is paused after device recovery.
    pub fn draw(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
    ) -> Result<bool> {
        self.draw_dirty(scene, background_appearance, None)
    }

    /// Presents a frame generated from the compositor's most recent commit.
    pub fn draw_compositor_frame(
        &mut self,
        compositor: &WindowCompositor,
        now: Instant,
        background_appearance: WindowBackgroundAppearance,
    ) {
        let partial_viewport = self
            .can_present_dirty(background_appearance)
            .then_some((self.width, self.height));
        // Pin tiles before the compositor snapshots the commit, not just during texture lookup.
        let atlas = self.atlas.clone();
        let _frame = atlas.begin_compositor_frame();
        compositor.draw(now, partial_viewport, |scene, damage| {
            self.draw_dirty(scene, background_appearance, damage)
                .log_err()
                == Some(true)
        });
    }

    fn draw_dirty(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
        damage: Option<&PresentDamage>,
    ) -> Result<bool> {
        if self.skip_draws {
            // skip drawing this frame, we just recovered from a device lost event
            // and so likely do not have the textures anymore that are required for drawing
            return Ok(false);
        }
        let resolved = self.resolve_damage(damage, background_appearance, false);
        self.draw_resolved(scene, background_appearance, resolved.as_ref())
    }

    /// Filters the main thread's full scene to the damaged region when partial presentation is possible.
    pub fn draw_dirty_unfiltered(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
        damage: Option<&PresentDamage>,
    ) -> Result<bool> {
        if self.skip_draws {
            return Ok(false);
        }
        let Some(resolved) = self.resolve_damage(damage, background_appearance, true) else {
            return self.draw_resolved(scene, background_appearance, None);
        };
        let dirty_bounds: SmallVec<[Bounds<ScaledPixels>; 8]> = resolved
            .dirty_rects
            .iter()
            .map(|rect| Bounds {
                origin: point(
                    ScaledPixels(rect.left as f32),
                    ScaledPixels(rect.top as f32),
                ),
                size: Size {
                    width: ScaledPixels((rect.right - rect.left) as f32),
                    height: ScaledPixels((rect.bottom - rect.top) as f32),
                },
            })
            .collect();
        let mut filtered = self.filtered_scene.take().unwrap_or_default();
        scene.filter_primitives_into_rects(&dirty_bounds, &mut filtered);
        let result = self.draw_resolved(&filtered, background_appearance, Some(&resolved));
        self.filtered_scene = Some(filtered);
        result
    }

    fn draw_resolved(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
        damage: Option<&ResolvedDamage>,
    ) -> Result<bool> {
        self.collect_texture_views(scene);
        let _context = self.lock_context();
        self.render(scene, background_appearance, damage)?;
        let presented = self.present(damage)?;
        if presented {
            self.has_presented_frame = true;
            self.last_background_appearance = Some(background_appearance);
        }
        Ok(presented)
    }

    fn lock_context(&self) -> Option<DeviceContextLock> {
        self.devices
            .as_ref()
            .map(|devices| DeviceContextLock::enter(&devices.device_context))
    }

    fn collect_texture_views(&mut self, scene: &Scene) {
        self.texture_views.clear();
        let texture_ids = scene
            .monochrome_sprites
            .iter()
            .map(|sprite| sprite.tile.texture_id)
            .chain(
                scene
                    .subpixel_sprites
                    .iter()
                    .map(|sprite| sprite.tile.texture_id),
            )
            .chain(
                scene
                    .polychrome_sprites
                    .iter()
                    .map(|sprite| sprite.tile.texture_id),
            );
        for texture_id in texture_ids {
            if self.texture_views.iter().any(|(id, _)| *id == texture_id) {
                continue;
            }
            if let Some(view) = self.atlas.get_texture_view(texture_id) {
                self.texture_views.push((texture_id, view));
            }
        }
    }

    fn texture_view(
        &self,
        texture_id: AtlasTextureId,
    ) -> Option<[Option<ID3D11ShaderResourceView>; 1]> {
        self.texture_views
            .iter()
            .find_map(|(id, view)| (*id == texture_id).then(|| view.clone()))
    }

    /// Clear the render target for `background_appearance` and encode every
    /// primitive batch of `scene` into it, without presenting. Shared by
    /// [`draw`](Self::draw) (which then presents) and
    /// [`render_to_image`](Self::render_to_image) (which reads the target back
    /// instead), so the two cannot drift.
    fn render(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
        damage: Option<&ResolvedDamage>,
    ) -> Result<()> {
        let depth_scale = quad_depth_scale(scene.quads.len());
        self.pre_draw(
            &match background_appearance {
                WindowBackgroundAppearance::Opaque => [1.0f32; 4],
                _ => [0.0f32; 4],
            },
            depth_scale,
            damage,
        )?;
        self.upload_scene_buffers(scene)?;

        let annotation = self
            .devices
            .as_ref()
            .and_then(|devices| devices.annotation.clone())
            .filter(|annotation| unsafe { annotation.GetStatus().as_bool() });

        let full_rect = RECT {
            left: 0,
            top: 0,
            right: self.width as i32,
            bottom: self.height as i32,
        };
        let scissor_rects: &[RECT] = match damage {
            Some(damage) => &damage.dirty_rects,
            None => slice::from_ref(&full_rect),
        };

        let multi_scissor = scissor_rects.len() > 1;
        for &scissor_rect in scissor_rects {
            {
                let devices = self.devices.as_ref().context("设备缺失")?;
                unsafe {
                    devices
                        .device_context
                        .RSSetScissorRects(Some(slice::from_ref(&scissor_rect)));
                }
            }

            if !scene.quads.is_empty() {
                let opaque_range = if multi_scissor {
                    intersecting_subrange(&scene.quads, 0..scene.quads.len(), scissor_rect, |quad| {
                        quad.bounds.intersect(&quad.content_mask.bounds)
                    })
                } else {
                    Some(0..scene.quads.len())
                };
                if let Some(opaque_range) = opaque_range {
                    self.set_viewport_depth_range(0.0, 1.0)?;
                    let _annotation = annotation.as_ref().map(|annotation| {
                        Annotation::new(
                            annotation,
                            HSTRING::from(format!("opaque quads ({})", opaque_range.len())),
                        )
                    });
                    self.draw_opaque_quads_range(opaque_range.start, opaque_range.len())?;
                }
            }

            let mut quad_cursor: u32 = 0;
            let mut path_tile_cursor = 0;
            for batch in scene.batches() {
                match batch {
                    PrimitiveBatch::Shadows(range) => {
                        let sub = if multi_scissor {
                            intersecting_subrange(&scene.shadows, range, scissor_rect, |shadow| {
                                let bounds = if shadow.inset != 0 {
                                    shadow.element_bounds
                                } else {
                                    shadow
                                        .bounds
                                        .dilate(ScaledPixels(3.0 * shadow.blur_radius.0))
                                };
                                bounds.intersect(&shadow.content_mask.bounds)
                            })
                        } else {
                            Some(range)
                        };
                        if let Some(sub) = sub {
                            let _annotation = annotation.as_ref().map(|annotation| {
                                Annotation::new(annotation, HSTRING::from("shadows"))
                            });
                            let depth = quad_depth(quad_cursor, depth_scale);
                            self.set_viewport_depth_range(depth, depth)?;
                            self.draw_shadows(sub.start, sub.len())
                        } else {
                            Ok(())
                        }
                    }
                    PrimitiveBatch::Quads(range) => {
                        quad_cursor += range.len() as u32;
                        let sub = if multi_scissor {
                            intersecting_subrange(&scene.quads, range, scissor_rect, |quad| {
                                quad.bounds.intersect(&quad.content_mask.bounds)
                            })
                        } else {
                            Some(range)
                        };
                        if let Some(sub) = sub {
                            let _annotation = annotation.as_ref().map(|annotation| {
                                Annotation::new(annotation, HSTRING::from("quads"))
                            });
                            self.set_viewport_depth_range(0.0, 1.0)?;
                            self.draw_quads(sub.start, sub.len())
                        } else {
                            Ok(())
                        }
                    }
                    PrimitiveBatch::Paths(range) => {
                        let tiles_start = path_tile_cursor;
                        let mut sub_tiles: Option<Range<usize>> = None;
                        if multi_scissor {
                            let mut cursor = tiles_start;
                            for path in &scene.paths[range] {
                                let count = path.tile_count();
                                let end = cursor + count;
                                if count > 0
                                    && bounds_intersects_rect(path.clipped_bounds(), scissor_rect)
                                {
                                    sub_tiles = Some(match sub_tiles {
                                        Some(existing) => existing.start..end,
                                        None => cursor..end,
                                    });
                                }
                                cursor = end;
                            }
                            path_tile_cursor = cursor;
                        } else {
                            path_tile_cursor += scene.paths[range]
                                .iter()
                                .map(PaintedPath::tile_count)
                                .sum::<usize>();
                            if tiles_start < path_tile_cursor {
                                sub_tiles = Some(tiles_start..path_tile_cursor);
                            }
                        }
                        if let Some(sub_tiles) = sub_tiles {
                            let _annotation = annotation.as_ref().map(|annotation| {
                                Annotation::new(annotation, HSTRING::from("paths"))
                            });
                            let depth = quad_depth(quad_cursor, depth_scale);
                            self.set_viewport_depth_range(depth, depth)?;
                            self.draw_paths(sub_tiles)
                        } else {
                            Ok(())
                        }
                    }
                    PrimitiveBatch::Underlines(range) => {
                        let sub = if multi_scissor {
                            intersecting_subrange(
                                &scene.underlines,
                                range,
                                scissor_rect,
                                |underline| {
                                    underline.bounds.intersect(&underline.content_mask.bounds)
                                },
                            )
                        } else {
                            Some(range)
                        };
                        if let Some(sub) = sub {
                            let _annotation = annotation.as_ref().map(|annotation| {
                                Annotation::new(annotation, HSTRING::from("underlines"))
                            });
                            let depth = quad_depth(quad_cursor, depth_scale);
                            self.set_viewport_depth_range(depth, depth)?;
                            self.draw_underlines(sub.start, sub.len())
                        } else {
                            Ok(())
                        }
                    }
                    PrimitiveBatch::MonochromeSprites { texture_id, range } => {
                        let sub = if multi_scissor {
                            intersecting_subrange(
                                &scene.monochrome_sprites,
                                range,
                                scissor_rect,
                                |sprite| {
                                    transformed_sprite_bounds(sprite.bounds, sprite.transformation)
                                        .intersect(&sprite.content_mask.bounds)
                                },
                            )
                        } else {
                            Some(range)
                        };
                        if let Some(sub) = sub {
                            let _annotation = annotation.as_ref().map(|annotation| {
                                Annotation::new(annotation, HSTRING::from("monochrome sprites"))
                            });
                            let depth = quad_depth(quad_cursor, depth_scale);
                            self.set_viewport_depth_range(depth, depth)?;
                            self.draw_monochrome_sprites(texture_id, sub.start, sub.len())
                        } else {
                            Ok(())
                        }
                    }
                    PrimitiveBatch::SubpixelSprites { texture_id, range } => {
                        let sub = if multi_scissor {
                            intersecting_subrange(
                                &scene.subpixel_sprites,
                                range,
                                scissor_rect,
                                |sprite| {
                                    transformed_sprite_bounds(sprite.bounds, sprite.transformation)
                                        .intersect(&sprite.content_mask.bounds)
                                },
                            )
                        } else {
                            Some(range)
                        };
                        if let Some(sub) = sub {
                            let _annotation = annotation.as_ref().map(|annotation| {
                                Annotation::new(annotation, HSTRING::from("subpixel sprites"))
                            });
                            let depth = quad_depth(quad_cursor, depth_scale);
                            self.set_viewport_depth_range(depth, depth)?;
                            self.draw_subpixel_sprites(texture_id, sub.start, sub.len())
                        } else {
                            Ok(())
                        }
                    }
                    PrimitiveBatch::PolychromeSprites { texture_id, range } => {
                        let sub = if multi_scissor {
                            intersecting_subrange(
                                &scene.polychrome_sprites,
                                range,
                                scissor_rect,
                                |sprite| sprite.bounds.intersect(&sprite.content_mask.bounds),
                            )
                        } else {
                            Some(range)
                        };
                        if let Some(sub) = sub {
                            let _annotation = annotation.as_ref().map(|annotation| {
                                Annotation::new(annotation, HSTRING::from("polychrome sprites"))
                            });
                            let depth = quad_depth(quad_cursor, depth_scale);
                            self.set_viewport_depth_range(depth, depth)?;
                            self.draw_polychrome_sprites(texture_id, sub.start, sub.len())
                        } else {
                            Ok(())
                        }
                    }
                    PrimitiveBatch::Surfaces(range) => {
                        let sub = if multi_scissor {
                            intersecting_subrange(&scene.surfaces, range, scissor_rect, |surface| {
                                surface.bounds.intersect(&surface.content_mask.bounds)
                            })
                        } else {
                            Some(range)
                        };
                        if let Some(sub) = sub {
                            let _annotation = annotation.as_ref().map(|annotation| {
                                Annotation::new(annotation, HSTRING::from("surfaces"))
                            });
                            let depth = quad_depth(quad_cursor, depth_scale);
                            self.set_viewport_depth_range(depth, depth)?;
                            self.draw_surfaces(&scene.surfaces[sub])
                        } else {
                            Ok(())
                        }
                    }
                    PrimitiveBatch::NativeViews(_) => Ok(()),
                }
                .with_context(|| {
                    format!(
                        "scene too large:\
                        {} paths, {} shadows, {} quads, {} underlines, {} mono, {} subpixel, {} poly, {} surfaces",
                        scene.paths.len(),
                        scene.shadows.len(),
                        scene.quads.len(),
                        scene.underlines.len(),
                        scene.monochrome_sprites.len(),
                        scene.subpixel_sprites.len(),
                        scene.polychrome_sprites.len(),
                        scene.surfaces.len(),
                    )
                })?;
            }
        }
        self.discard_depth_buffer();
        Ok(())
    }

    /// Render `scene` to an offscreen CPU image **without presenting** so
    /// the window need never be shown or visible (the macOS headless path
    /// goes through MetalRenderer; this is the Windows analogue). Draws into
    /// the existing render target, copies it into a `D3D11_USAGE_STAGING`
    /// texture, maps it, and converts BGRA to RGBA.
    #[cfg(feature = "test-support")]
    pub fn render_to_image(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
    ) -> Result<image::RgbaImage> {
        // A pending device-lost recovery (`skip_draws`) leaves the atlas holding
        // tile references from the previous device; drawing before the forced
        // re-render rebuilds them panics in `DirectXAtlasTextures::texture`.
        anyhow::ensure!(
            !self.skip_draws,
            "设备丢失恢复期间 render_to_image 不可用"
        );
        self.collect_texture_views(scene);
        let _context = self.lock_context();
        self.render(scene, background_appearance, None)?;

        let devices = self.devices.as_ref().context("设备缺失")?;
        let device = &devices.device;
        let context = &devices.device_context;
        let resources = self.resources.as_ref().context("资源缺失")?;
        let render_target = resources
            .render_target
            .as_ref()
            .context("渲染目标缺失")?;

        // A CPU-readable copy of the render target.
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { render_target.GetDesc(&mut desc) };
        let width = desc.Width;
        let height = desc.Height;
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            MipLevels: 1,
            ArraySize: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..desc
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging))? };
        let staging = staging.context("创建暂存纹理失败")?;
        unsafe { context.CopyResource(&staging, render_target) };

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))? };
        let row_bytes = (width as usize) * 4;
        let mut pixels = vec![0u8; row_bytes * height as usize];
        // SAFETY: `Map` succeeded, so `pData` points at `RowPitch * height`
        // readable bytes for as long as the mapping is held, and `RowPitch >=
        // row_bytes` (it only ever adds trailing padding). `pixels` is sized
        // `row_bytes * height`, so every copy stays in bounds on both sides,
        // and the regions cannot overlap (`pixels` is a fresh allocation).
        unsafe {
            let src = mapped.pData as *const u8;
            for row in 0..height as usize {
                let s = src.add(row * mapped.RowPitch as usize);
                let d = pixels.as_mut_ptr().add(row * row_bytes);
                std::ptr::copy_nonoverlapping(s, d, row_bytes);
            }
            context.Unmap(&staging, 0);
        }
        // The render target is BGRA; image::RgbaImage expects RGBA.
        for px in pixels.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        image::RgbaImage::from_raw(width, height, pixels)
            .context("从暂存读回构建 RgbaImage 失败")
    }

    fn set_viewport_depth_range(&self, minimum_depth: f32, maximum_depth: f32) -> Result<()> {
        let devices = self.devices.as_ref().context("devices missing")?;
        let resources = self.resources.as_ref().context("resources missing")?;
        // Equal endpoints collapse every shader depth to the same value.
        let viewport = D3D11_VIEWPORT {
            MinDepth: minimum_depth,
            MaxDepth: maximum_depth,
            ..resources.viewport
        };
        unsafe {
            devices
                .device_context
                .RSSetViewports(Some(slice::from_ref(&viewport)))
        };
        Ok(())
    }

    fn draw_opaque_quads_range(&self, first_quad: usize, quad_count: usize) -> Result<()> {
        let devices = self.devices.as_ref().context("devices missing")?;
        self.pipelines.opaque_quad_pipeline.draw_range(
            &devices.device_context,
            &self.pipelines.quad_pipeline,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            first_quad as u32,
            quad_count as u32,
        )
    }

    /// Requests device recovery if resizing leaves the window without a render target.
    pub fn resize(&mut self, new_size: Size<DevicePixels>) {
        if let Err(error) = self.try_resize(new_size) {
            log::error!("调整渲染器大小失败，正在使设备失效: {error}");
            self.invalidate_devices.store(true, Ordering::Release);
        }
    }

    fn try_resize(&mut self, new_size: Size<DevicePixels>) -> Result<()> {
        let width = new_size.width.0.max(1) as u32;
        let height = new_size.height.0.max(1) as u32;
        if self.width == width && self.height == height {
            return Ok(());
        }
        self.width = width;
        self.height = height;
        self.has_presented_frame = false;

        // Clear the render target before resizing
        let devices = self.devices.as_ref().context("设备缺失")?;
        unsafe { devices.device_context.OMSetRenderTargets(None, None) };
        let resources = self.resources.as_mut().context("资源缺失")?;
        resources.render_target.take();
        resources.render_target_view.take();

        // Resizing the swap chain requires a call to the underlying DXGI adapter, which can return the device removed error.
        // The app might have moved to a monitor that's attached to a different graphics device.
        // When a graphics device is removed or reset, the desktop resolution often changes, resulting in a window size change.
        // But here we just return the error, because we are handling device lost scenarios elsewhere.
        unsafe {
            resources
                .swap_chain
                .ResizeBuffers(
                    BUFFER_COUNT as u32,
                    width,
                    height,
                    RENDER_TARGET_FORMAT,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )
                .context("调整交换链大小失败")?;
        }

        resources.recreate_resources(devices, width, height)?;

        unsafe {
            devices.device_context.OMSetRenderTargets(
                Some(slice::from_ref(&resources.render_target_view)),
                resources.depth_stencil_view.as_ref(),
            );
        }

        Ok(())
    }

    fn upload_scene_buffers(&mut self, scene: &Scene) -> Result<()> {
        let devices = self.devices.as_ref().context("设备缺失")?;

        if !scene.shadows.is_empty() {
            self.pipelines.shadow_pipeline.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.shadows,
            )?;
        }

        if !scene.quads.is_empty() {
            self.pipelines.quad_pipeline.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.quads,
            )?;
        }

        if !scene.paths.is_empty() {
            self.path_buffers.fill(&scene.paths);
            let PathBuffers {
                paints,
                curves,
                tiles,
            } = &self.path_buffers;

            self.pipelines.path_tile_pipeline.update_buffer(
                &devices.device,
                &devices.device_context,
                tiles,
            )?;
            self.pipelines
                .path_curves
                .write(&devices.device, &devices.device_context, curves)?;
            self.pipelines
                .path_paints
                .write(&devices.device, &devices.device_context, paints)?;
            let buffers = [
                self.pipelines.path_curves.view.clone(),
                self.pipelines.path_paints.view.clone(),
            ];
            unsafe {
                devices
                    .device_context
                    .VSSetShaderResources(2, Some(&buffers));
                devices
                    .device_context
                    .PSSetShaderResources(2, Some(&buffers));
            }
        }

        if !scene.underlines.is_empty() {
            self.pipelines.underline_pipeline.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.underlines,
            )?;
        }

        if !scene.monochrome_sprites.is_empty() {
            self.pipelines.mono_sprites.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.monochrome_sprites,
            )?;
        }

        if !scene.subpixel_sprites.is_empty() {
            self.pipelines.subpixel_sprites.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.subpixel_sprites,
            )?;
        }

        if !scene.polychrome_sprites.is_empty() {
            self.pipelines.poly_sprites.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.polychrome_sprites,
            )?;
        }

        Ok(())
    }

    fn draw_shadows(&mut self, start: usize, len: usize) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("设备缺失")?;
        self.pipelines.shadow_pipeline.draw_range(
            &devices.device_context,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("批处理参数缓冲区缺失")?,
            start as u32,
            len as u32,
        )
    }

    fn draw_quads(&mut self, start: usize, len: usize) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("设备缺失")?;
        self.pipelines.quad_pipeline.draw_range(
            &devices.device_context,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("批处理参数缓冲区缺失")?,
            start as u32,
            len as u32,
        )
    }

    fn draw_paths(&mut self, tile_range: Range<usize>) -> Result<()> {
        if tile_range.is_empty() {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("设备缺失")?;
        self.pipelines.path_tile_pipeline.draw_range(
            &devices.device_context,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("batch params buffer missing")?,
            tile_range.start as u32,
            tile_range.len() as u32,
        )
    }

    fn draw_underlines(&mut self, start: usize, len: usize) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("设备缺失")?;
        self.pipelines.underline_pipeline.draw_range(
            &devices.device_context,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("批处理参数缓冲区缺失")?,
            start as u32,
            len as u32,
        )
    }

    fn draw_monochrome_sprites(
        &mut self,
        texture_id: AtlasTextureId,
        start: usize,
        len: usize,
    ) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("设备缺失")?;
        let Some(texture_view) = self.texture_view(texture_id) else {
            return Ok(());
        };
        self.pipelines.mono_sprites.draw_range_with_texture(
            &devices.device_context,
            &texture_view,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("批处理参数缓冲区缺失")?,
            slice::from_ref(&self.globals.sampler),
            start as u32,
            len as u32,
        )
    }

    fn draw_subpixel_sprites(
        &mut self,
        texture_id: AtlasTextureId,
        start: usize,
        len: usize,
    ) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("设备缺失")?;
        let Some(texture_view) = self.texture_view(texture_id) else {
            return Ok(());
        };
        self.pipelines.subpixel_sprites.draw_range_with_texture(
            &devices.device_context,
            &texture_view,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("批处理参数缓冲区缺失")?,
            slice::from_ref(&self.globals.sampler),
            start as u32,
            len as u32,
        )
    }

    fn draw_polychrome_sprites(
        &mut self,
        texture_id: AtlasTextureId,
        start: usize,
        len: usize,
    ) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("设备缺失")?;
        let Some(texture_view) = self.texture_view(texture_id) else {
            return Ok(());
        };
        self.pipelines.poly_sprites.draw_range_with_texture(
            &devices.device_context,
            &texture_view,
            self.globals
                .batch_params_buffer
                .as_ref()
                .context("批处理参数缓冲区缺失")?,
            slice::from_ref(&self.globals.sampler),
            start as u32,
            len as u32,
        )
    }

    fn draw_surfaces(&mut self, surfaces: &[PaintSurface]) -> Result<()> {
        if surfaces.is_empty() {
            return Ok(());
        }
        Ok(())
    }

    /// Returns the specifications of the GPU used by this renderer.
    pub fn gpu_specs(&self) -> Result<GpuSpecs> {
        let devices = self.devices.as_ref().context("设备缺失")?;
        let desc = unsafe { devices.adapter.GetDesc1() }?;
        let is_software_emulated = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
        let device_name = String::from_utf16_lossy(&desc.Description)
            .trim_matches(char::from(0))
            .to_string();
        let driver_name = match desc.VendorId {
            0x10DE => "NVIDIA Corporation".to_string(),
            0x1002 => "AMD Corporation".to_string(),
            0x8086 => "Intel Corporation".to_string(),
            id => format!("未知供应商 (ID: {:#X})", id),
        };
        let driver_version = unsafe { devices.adapter.CheckInterfaceSupport(&IDXGIDevice::IID) }
            .map(|version| {
                format!(
                    "{}.{}.{}.{}",
                    version >> 48,
                    (version >> 32) & 0xFFFF,
                    (version >> 16) & 0xFFFF,
                    version & 0xFFFF
                )
            })
            .context("获取 GPU 驱动信息失败")
            .log_err()
            .unwrap_or("未知驱动".to_string());
        Ok(GpuSpecs {
            is_software_emulated,
            device_name,
            driver_name,
            driver_info: driver_version,
        })
    }

    /// Resumes drawing after the scene has been rebuilt with the recovered device.
    pub fn mark_drawable(&mut self) {
        self.skip_draws = false;
    }
}

impl DirectXResources {
    pub fn new(
        devices: &DirectXRendererDevices,
        width: u32,
        height: u32,
        hwnd: HWND,
        disable_direct_composition: bool,
    ) -> Result<Self> {
        let swap_chain = if disable_direct_composition {
            create_swap_chain(&devices.dxgi_factory, &devices.device, hwnd, width, height)?
        } else {
            create_swap_chain_for_composition(
                &devices.dxgi_factory,
                &devices.device,
                width,
                height,
            )?
        };

        let (
            render_target,
            render_target_view,
            depth_stencil_texture,
            depth_stencil_view,
            viewport,
        ) = create_resources(devices, &swap_chain, width, height)?;
        set_rasterizer_state(&devices.device, &devices.device_context)?;

        Ok(Self {
            swap_chain,
            render_target: Some(render_target),
            render_target_view,
            depth_stencil_texture,
            depth_stencil_view,
            viewport,
        })
    }

    #[inline]
    fn recreate_resources(
        &mut self,
        devices: &DirectXRendererDevices,
        width: u32,
        height: u32,
    ) -> Result<()> {
        let (
            render_target,
            render_target_view,
            depth_stencil_texture,
            depth_stencil_view,
            viewport,
        ) = create_resources(devices, &self.swap_chain, width, height)?;
        self.render_target = Some(render_target);
        self.render_target_view = render_target_view;
        self.depth_stencil_texture = depth_stencil_texture;
        self.depth_stencil_view = depth_stencil_view;
        self.viewport = viewport;
        Ok(())
    }
}

impl DirectXRenderPipelines {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        let shadow_pipeline = PipelineState::new(
            device,
            "shadow_pipeline",
            ShaderModule::Shadow,
            4,
            create_blend_state(device)?,
        )?;
        let quad_pipeline = PipelineState::new(
            device,
            "quad_pipeline",
            ShaderModule::Quad,
            64,
            create_blend_state(device)?,
        )?;
        let path_tile_pipeline = PipelineState::new(
            device,
            "path_tile_pipeline",
            ShaderModule::PathTile,
            64,
            create_blend_state(device)?,
        )?;
        let path_curves = StructuredBuffer::new(device, "path_curves", 256)?;
        let path_paints = StructuredBuffer::new(device, "path_paints", 64)?;
        let underline_pipeline = PipelineState::new(
            device,
            "underline_pipeline",
            ShaderModule::Underline,
            4,
            create_blend_state(device)?,
        )?;
        let mono_sprites = PipelineState::new(
            device,
            "monochrome_sprite_pipeline",
            ShaderModule::MonochromeSprite,
            512,
            create_blend_state(device)?,
        )?;
        let subpixel_sprites = PipelineState::new(
            device,
            "subpixel_sprite_pipeline",
            ShaderModule::SubpixelSprite,
            512,
            create_blend_state_for_subpixel_rendering(device)?,
        )?;
        let poly_sprites = PipelineState::new(
            device,
            "polychrome_sprite_pipeline",
            ShaderModule::PolychromeSprite,
            16,
            create_blend_state(device)?,
        )?;
        let opaque_quad_pipeline = OpaqueQuadPipeline::new(device)?;

        Ok(Self {
            shadow_pipeline,
            quad_pipeline,
            opaque_quad_pipeline,
            path_tile_pipeline,
            path_curves,
            path_paints,
            underline_pipeline,
            mono_sprites,
            subpixel_sprites,
            poly_sprites,
        })
    }
}

impl DirectComposition {
    pub fn new(dxgi_device: &IDXGIDevice, hwnd: HWND) -> Result<Self> {
        let comp_device = get_comp_device(dxgi_device)?;
        let comp_target = unsafe { comp_device.CreateTargetForHwnd(hwnd, false) }?;
        let comp_visual = unsafe { comp_device.CreateVisual() }?;

        Ok(Self {
            comp_device,
            comp_target,
            comp_visual,
        })
    }

    pub fn set_swap_chain(&self, swap_chain: &IDXGISwapChain1) -> Result<()> {
        unsafe {
            self.comp_visual.SetContent(swap_chain)?;
            self.comp_target.SetRoot(&self.comp_visual)?;
            self.comp_device.Commit()?;
        }
        Ok(())
    }
}

impl DirectXGlobalElements {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        let global_params_buffer = create_constant_buffer::<GlobalParams>(device)?;
        let batch_params_buffer = create_constant_buffer::<BatchParams>(device)?;

        let sampler = unsafe {
            let desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MipLODBias: 0.0,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_ALWAYS,
                BorderColor: [0.0; 4],
                MinLOD: 0.0,
                MaxLOD: D3D11_FLOAT32_MAX,
            };
            let mut output = None;
            device.CreateSamplerState(&desc, Some(&mut output))?;
            output
        };

        Ok(Self {
            global_params_buffer,
            batch_params_buffer,
            sampler,
        })
    }
}

#[derive(Debug, Default)]
#[repr(C)]
struct GlobalParams {
    gamma_ratios: [f32; 4],
    viewport_size: [f32; 2],
    grayscale_enhanced_contrast: f32,
    subpixel_enhanced_contrast: f32,
    is_bgr: u32,
    depth_scale: f32,
    _pad: [u32; 2],
}

#[derive(Clone, Copy, Debug, Default)]
#[repr(C, align(16))]
struct BatchParams {
    start_index: u32,
    _padding: [u32; 3],
}

struct StructuredBuffer<T> {
    label: &'static str,
    buffer: ID3D11Buffer,
    capacity: usize,
    view: Option<ID3D11ShaderResourceView>,
    _marker: std::marker::PhantomData<T>,
}

impl<T> StructuredBuffer<T> {
    fn new(device: &ID3D11Device, label: &'static str, capacity: usize) -> Result<Self> {
        let buffer = create_buffer(device, std::mem::size_of::<T>(), capacity)?;
        let view = create_buffer_view(device, &buffer)?;
        Ok(StructuredBuffer {
            label,
            buffer,
            capacity,
            view,
            _marker: std::marker::PhantomData,
        })
    }

    fn write(
        &mut self,
        device: &ID3D11Device,
        device_context: &ID3D11DeviceContext,
        data: &[T],
    ) -> Result<()> {
        self.ensure_capacity(device, data.len())?;
        update_buffer(device_context, &self.buffer, data)
    }

    fn ensure_capacity(&mut self, device: &ID3D11Device, len: usize) -> Result<()> {
        if self.capacity < len {
            let element_size = std::mem::size_of::<T>().max(1);
            let required_size = len.checked_mul(element_size);
            anyhow::ensure!(
                required_size.is_some_and(|size| size <= MAX_INSTANCE_BUFFER_SIZE),
                "{} 缓冲区需要 {len} 个 {element_size} 字节的元素,超过字节上限 {MAX_INSTANCE_BUFFER_SIZE}",
                self.label
            );
            let new_capacity = len
                .next_power_of_two()
                .min(MAX_INSTANCE_BUFFER_SIZE / element_size);
            log::debug!(
                "正在将 {} 缓冲区大小从 {} 更新为 {}",
                self.label,
                self.capacity,
                new_capacity
            );
            let buffer = create_buffer(device, std::mem::size_of::<T>(), new_capacity)?;
            let view = create_buffer_view(device, &buffer)?;
            self.buffer = buffer;
            self.view = view;
            self.capacity = new_capacity;
        }
        Ok(())
    }
}

struct PipelineState<T> {
    vertex: ID3D11VertexShader,
    fragment: ID3D11PixelShader,
    instances: StructuredBuffer<T>,
    blend_state: ID3D11BlendState,
    depth_stencil_state: ID3D11DepthStencilState,
}

impl<T> PipelineState<T> {
    fn new(
        device: &ID3D11Device,
        label: &'static str,
        shader_module: ShaderModule,
        buffer_size: usize,
        blend_state: ID3D11BlendState,
    ) -> Result<Self> {
        let vertex = {
            let raw_shader = RawShaderBytes::new(shader_module, ShaderTarget::Vertex)?;
            create_vertex_shader(device, raw_shader.as_bytes())?
        };
        let fragment = {
            let raw_shader = RawShaderBytes::new(shader_module, ShaderTarget::Fragment)?;
            create_fragment_shader(device, raw_shader.as_bytes())?
        };

        Ok(PipelineState {
            vertex,
            fragment,
            instances: StructuredBuffer::new(device, label, buffer_size)?,
            blend_state,
            depth_stencil_state: create_depth_stencil_state(device, D3D11_DEPTH_WRITE_MASK_ZERO)?,
        })
    }

    fn update_buffer(
        &mut self,
        device: &ID3D11Device,
        device_context: &ID3D11DeviceContext,
        data: &[T],
    ) -> Result<()> {
        self.instances.write(device, device_context, data)
    }

    fn draw_range(
        &self,
        device_context: &ID3D11DeviceContext,
        batch_params_buffer: &ID3D11Buffer,
        first_instance: u32,
        instance_count: u32,
    ) -> Result<()> {
        self.ensure_range(first_instance, instance_count)?;
        update_batch_start(device_context, batch_params_buffer, first_instance)?;
        set_pipeline_state(
            device_context,
            slice::from_ref(&self.instances.view),
            D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
            &self.vertex,
            &self.fragment,
            &self.blend_state,
            &self.depth_stencil_state,
        );
        unsafe {
            device_context.DrawInstanced(4, instance_count, 0, 0);
        }
        Ok(())
    }

    fn draw_range_with_texture(
        &self,
        device_context: &ID3D11DeviceContext,
        texture: &[Option<ID3D11ShaderResourceView>],
        batch_params_buffer: &ID3D11Buffer,
        sampler: &[Option<ID3D11SamplerState>],
        first_instance: u32,
        instance_count: u32,
    ) -> Result<()> {
        self.ensure_range(first_instance, instance_count)?;
        update_batch_start(device_context, batch_params_buffer, first_instance)?;
        set_pipeline_state(
            device_context,
            slice::from_ref(&self.instances.view),
            D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
            &self.vertex,
            &self.fragment,
            &self.blend_state,
            &self.depth_stencil_state,
        );
        unsafe {
            device_context.PSSetSamplers(0, Some(sampler));
            device_context.VSSetShaderResources(0, Some(texture));
            device_context.PSSetShaderResources(0, Some(texture));
            device_context.DrawInstanced(4, instance_count, 0, 0);
            let unbound = [None];
            device_context.VSSetShaderResources(0, Some(&unbound));
            device_context.PSSetShaderResources(0, Some(&unbound));
        }
        Ok(())
    }

    fn ensure_range(&self, first_instance: u32, instance_count: u32) -> Result<()> {
        anyhow::ensure!(
            first_instance as usize + instance_count as usize <= self.instances.capacity,
            "DirectX instance range exceeds the {} buffer",
            self.instances.label
        );
        Ok(())
    }
}

/// Draws opaque rectangles ahead of everything else, writing depth so that
/// later passes skip the pixels they cover.
struct OpaqueQuadPipeline {
    vertex: ID3D11VertexShader,
    fragment: ID3D11PixelShader,
    blend_state: ID3D11BlendState,
    depth_stencil_state: ID3D11DepthStencilState,
}

impl OpaqueQuadPipeline {
    fn new(device: &ID3D11Device) -> Result<Self> {
        let vertex = {
            let raw_shader = RawShaderBytes::new(ShaderModule::OpaqueQuad, ShaderTarget::Vertex)?;
            create_vertex_shader(device, raw_shader.as_bytes())?
        };
        let fragment = {
            let raw_shader = RawShaderBytes::new(ShaderModule::OpaqueQuad, ShaderTarget::Fragment)?;
            create_fragment_shader(device, raw_shader.as_bytes())?
        };
        Ok(OpaqueQuadPipeline {
            vertex,
            fragment,
            blend_state: create_opaque_blend_state(device)?,
            depth_stencil_state: create_depth_stencil_state(device, D3D11_DEPTH_WRITE_MASK_ALL)?,
        })
    }

    /// Draws quads in `first_quad..first_quad + quad_count`, last first. The vertex shader drops
    /// all but opaque rectangles.
    fn draw_range(
        &self,
        device_context: &ID3D11DeviceContext,
        quad_pipeline: &PipelineState<Quad>,
        batch_params_buffer: &ID3D11Buffer,
        first_quad: u32,
        quad_count: u32,
    ) -> Result<()> {
        if quad_count == 0 {
            return Ok(());
        }
        quad_pipeline.ensure_range(first_quad, quad_count)?;
        // Drawing front to back lets the depth test skip pixels that a later
        // quad already covers.
        update_batch_start(
            device_context,
            batch_params_buffer,
            first_quad + quad_count - 1,
        )?;
        set_pipeline_state(
            device_context,
            slice::from_ref(&quad_pipeline.instances.view),
            D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
            &self.vertex,
            &self.fragment,
            &self.blend_state,
            &self.depth_stencil_state,
        );
        unsafe { device_context.DrawInstanced(4, quad_count, 0, 0) };
        Ok(())
    }
}

impl Drop for D3D11Renderer {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        if let Some(devices) = &self.devices {
            report_live_objects(&devices.device).ok();
        }
    }
}

#[inline]
fn get_comp_device(dxgi_device: &IDXGIDevice) -> Result<IDCompositionDevice> {
    Ok(unsafe { DCompositionCreateDevice(dxgi_device)? })
}

fn create_swap_chain_for_composition(
    dxgi_factory: &IDXGIFactory6,
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<IDXGISwapChain1> {
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: RENDER_TARGET_FORMAT,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: BUFFER_COUNT as u32,
        // Composition SwapChains only support the DXGI_SCALING_STRETCH Scaling.
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
        Flags: 0,
    };
    Ok(unsafe { dxgi_factory.CreateSwapChainForComposition(device, &desc, None)? })
}

fn create_swap_chain(
    dxgi_factory: &IDXGIFactory6,
    device: &ID3D11Device,
    hwnd: HWND,
    width: u32,
    height: u32,
) -> Result<IDXGISwapChain1> {
    use windows::Win32::Graphics::Dxgi::DXGI_MWA_NO_ALT_ENTER;

    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: RENDER_TARGET_FORMAT,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: BUFFER_COUNT as u32,
        Scaling: DXGI_SCALING_NONE,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        Flags: 0,
    };
    let swap_chain =
        unsafe { dxgi_factory.CreateSwapChainForHwnd(device, hwnd, &desc, None, None) }?;
    unsafe { dxgi_factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER) }?;
    Ok(swap_chain)
}

#[inline]
fn create_resources(
    devices: &DirectXRendererDevices,
    swap_chain: &IDXGISwapChain1,
    width: u32,
    height: u32,
) -> Result<(
    ID3D11Texture2D,
    Option<ID3D11RenderTargetView>,
    ID3D11Texture2D,
    Option<ID3D11DepthStencilView>,
    D3D11_VIEWPORT,
)> {
    let (render_target, render_target_view) =
        create_render_target_and_its_view(swap_chain, &devices.device)?;
    let (depth_stencil_texture, depth_stencil_view) =
        create_depth_stencil_texture_and_view(&devices.device, width, height)?;
    let viewport = set_viewport(&devices.device_context, width as f32, height as f32);
    Ok((
        render_target,
        render_target_view,
        depth_stencil_texture,
        depth_stencil_view,
        viewport,
    ))
}

#[inline]
fn create_render_target_and_its_view(
    swap_chain: &IDXGISwapChain1,
    device: &ID3D11Device,
) -> Result<(ID3D11Texture2D, Option<ID3D11RenderTargetView>)> {
    let render_target: ID3D11Texture2D = unsafe { swap_chain.GetBuffer(0) }?;
    let mut render_target_view = None;
    unsafe { device.CreateRenderTargetView(&render_target, None, Some(&mut render_target_view))? };
    Ok((render_target, render_target_view))
}

#[inline]
fn set_viewport(device_context: &ID3D11DeviceContext, width: f32, height: f32) -> D3D11_VIEWPORT {
    let viewport = [D3D11_VIEWPORT {
        TopLeftX: 0.0,
        TopLeftY: 0.0,
        Width: width,
        Height: height,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    }];
    unsafe { device_context.RSSetViewports(Some(&viewport)) };
    viewport[0]
}

#[inline]
fn create_depth_stencil_texture_and_view(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<(ID3D11Texture2D, Option<ID3D11DepthStencilView>)> {
    let texture = unsafe {
        let mut output = None;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_D32_FLOAT,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_DEPTH_STENCIL.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        device.CreateTexture2D(&desc, None, Some(&mut output))?;
        output.unwrap()
    };
    let mut view = None;
    unsafe { device.CreateDepthStencilView(&texture, None, Some(&mut view))? };
    Ok((texture, view))
}

#[inline]
fn set_rasterizer_state(device: &ID3D11Device, device_context: &ID3D11DeviceContext) -> Result<()> {
    let desc = D3D11_RASTERIZER_DESC {
        FillMode: D3D11_FILL_SOLID,
        CullMode: D3D11_CULL_NONE,
        FrontCounterClockwise: false.into(),
        DepthBias: 0,
        DepthBiasClamp: 0.0,
        SlopeScaledDepthBias: 0.0,
        DepthClipEnable: true.into(),
        ScissorEnable: true.into(),
        MultisampleEnable: true.into(),
        AntialiasedLineEnable: false.into(),
    };
    let rasterizer_state = unsafe {
        let mut state = None;
        device.CreateRasterizerState(&desc, Some(&mut state))?;
        state.unwrap()
    };
    unsafe { device_context.RSSetState(&rasterizer_state) };
    Ok(())
}

// https://learn.microsoft.com/en-us/windows/win32/api/d3d11/ns-d3d11-d3d11_blend_desc
#[inline]
fn create_blend_state(device: &ID3D11Device) -> Result<ID3D11BlendState> {
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0].BlendEnable = true.into();
    desc.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].SrcBlend = D3D11_BLEND_SRC_ALPHA;
    desc.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
    desc.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
    desc.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_INV_SRC_ALPHA;
    desc.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
    unsafe {
        let mut state = None;
        device.CreateBlendState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

#[inline]
fn create_opaque_blend_state(device: &ID3D11Device) -> Result<ID3D11BlendState> {
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0].BlendEnable = false.into();
    desc.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].SrcBlend = D3D11_BLEND_ONE;
    desc.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
    desc.RenderTarget[0].DestBlend = D3D11_BLEND_ZERO;
    desc.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_ZERO;
    desc.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
    unsafe {
        let mut state = None;
        device.CreateBlendState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

#[inline]
fn create_depth_stencil_state(
    device: &ID3D11Device,
    write_mask: D3D11_DEPTH_WRITE_MASK,
) -> Result<ID3D11DepthStencilState> {
    let stencil_op = D3D11_DEPTH_STENCILOP_DESC {
        StencilFailOp: D3D11_STENCIL_OP_KEEP,
        StencilDepthFailOp: D3D11_STENCIL_OP_KEEP,
        StencilPassOp: D3D11_STENCIL_OP_KEEP,
        StencilFunc: D3D11_COMPARISON_ALWAYS,
    };
    let desc = D3D11_DEPTH_STENCIL_DESC {
        DepthEnable: true.into(),
        DepthWriteMask: write_mask,
        DepthFunc: D3D11_COMPARISON_GREATER,
        StencilEnable: false.into(),
        StencilReadMask: D3D11_DEFAULT_STENCIL_READ_MASK as u8,
        StencilWriteMask: D3D11_DEFAULT_STENCIL_WRITE_MASK as u8,
        FrontFace: stencil_op,
        BackFace: stencil_op,
    };
    unsafe {
        let mut state = None;
        device.CreateDepthStencilState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

#[inline]
fn create_blend_state_for_subpixel_rendering(device: &ID3D11Device) -> Result<ID3D11BlendState> {
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0].BlendEnable = true.into();
    desc.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].SrcBlend = D3D11_BLEND_SRC1_COLOR;
    desc.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC1_COLOR;
    // It does not make sense to draw transparent subpixel-rendered text, since it cannot be meaningfully alpha-blended onto anything else.
    desc.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
    desc.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_ZERO;
    desc.RenderTarget[0].RenderTargetWriteMask =
        D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8 & !D3D11_COLOR_WRITE_ENABLE_ALPHA.0 as u8;

    unsafe {
        let mut state = None;
        device.CreateBlendState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

#[inline]
fn create_vertex_shader(device: &ID3D11Device, bytes: &[u8]) -> Result<ID3D11VertexShader> {
    unsafe {
        let mut shader = None;
        device.CreateVertexShader(bytes, None, Some(&mut shader))?;
        Ok(shader.unwrap())
    }
}

#[inline]
fn create_fragment_shader(device: &ID3D11Device, bytes: &[u8]) -> Result<ID3D11PixelShader> {
    unsafe {
        let mut shader = None;
        device.CreatePixelShader(bytes, None, Some(&mut shader))?;
        Ok(shader.unwrap())
    }
}

#[inline]
fn create_constant_buffer<T>(device: &ID3D11Device) -> Result<Option<ID3D11Buffer>> {
    const { assert!(std::mem::size_of::<T>() != 0 && std::mem::size_of::<T>().is_multiple_of(16)) };
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: std::mem::size_of::<T>() as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let mut buffer = None;
    unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer)) }?;
    Ok(buffer)
}

#[inline]
fn create_buffer(
    device: &ID3D11Device,
    element_size: usize,
    buffer_size: usize,
) -> Result<ID3D11Buffer> {
    let byte_width = element_size
        .checked_mul(buffer_size)
        .and_then(|size| u32::try_from(size).ok())
        .context("structured buffer size overflows u32")?;
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: byte_width,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0 as u32,
        StructureByteStride: u32::try_from(element_size)
            .context("structured buffer stride overflows u32")?,
    };
    let mut buffer = None;
    unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer)) }?;
    Ok(buffer.unwrap())
}

#[inline]
fn create_buffer_view(
    device: &ID3D11Device,
    buffer: &ID3D11Buffer,
) -> Result<Option<ID3D11ShaderResourceView>> {
    let mut view = None;
    unsafe { device.CreateShaderResourceView(buffer, None, Some(&mut view)) }?;
    Ok(view)
}

#[inline]
fn update_buffer<T>(
    device_context: &ID3D11DeviceContext,
    buffer: &ID3D11Buffer,
    data: &[T],
) -> Result<()> {
    unsafe {
        let mut dest = std::mem::zeroed();
        device_context.Map(buffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut dest))?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), dest.pData as _, data.len());
        device_context.Unmap(buffer, 0);
    }
    Ok(())
}

#[inline]
fn update_batch_start(
    device_context: &ID3D11DeviceContext,
    buffer: &ID3D11Buffer,
    first_instance: u32,
) -> Result<()> {
    update_buffer(
        device_context,
        buffer,
        &[BatchParams {
            start_index: first_instance,
            _padding: [0; 3],
        }],
    )
}

#[inline]
fn set_pipeline_state(
    device_context: &ID3D11DeviceContext,
    buffer_view: &[Option<ID3D11ShaderResourceView>],
    topology: D3D_PRIMITIVE_TOPOLOGY,
    vertex_shader: &ID3D11VertexShader,
    fragment_shader: &ID3D11PixelShader,
    blend_state: &ID3D11BlendState,
    depth_stencil_state: &ID3D11DepthStencilState,
) {
    unsafe {
        device_context.VSSetShaderResources(1, Some(buffer_view));
        device_context.PSSetShaderResources(1, Some(buffer_view));
        device_context.IASetPrimitiveTopology(topology);
        device_context.VSSetShader(vertex_shader, None);
        device_context.PSSetShader(fragment_shader, None);
        device_context.OMSetBlendState(blend_state, None, 0xFFFFFFFF);
        device_context.OMSetDepthStencilState(depth_stencil_state, 0);
    }
}

#[cfg(debug_assertions)]
fn report_live_objects(device: &ID3D11Device) -> Result<()> {
    let debug_device: ID3D11Debug = device.cast()?;
    unsafe {
        debug_device.ReportLiveDeviceObjects(D3D11_RLDO_DETAIL)?;
    }
    Ok(())
}

const BUFFER_COUNT: usize = 3;

pub(crate) mod shader_resources {
    use anyhow::Result;

    #[cfg(debug_assertions)]
    use windows::{
        Win32::Graphics::Direct3D::{
            Fxc::{D3DCOMPILE_DEBUG, D3DCOMPILE_SKIP_OPTIMIZATION, D3DCompileFromFile},
            ID3DBlob,
        },
        core::{HSTRING, PCSTR},
    };

    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    pub(crate) enum ShaderModule {
        Quad,
        OpaqueQuad,
        Shadow,
        Underline,
        PathTile,
        MonochromeSprite,
        SubpixelSprite,
        PolychromeSprite,
    }

    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    pub(crate) enum ShaderTarget {
        Vertex,
        Fragment,
    }

    pub(crate) struct RawShaderBytes<'t> {
        inner: &'t [u8],

        #[cfg(debug_assertions)]
        _blob: ID3DBlob,
    }

    impl<'t> RawShaderBytes<'t> {
        pub(crate) fn new(module: ShaderModule, target: ShaderTarget) -> Result<Self> {
            #[cfg(not(debug_assertions))]
            {
                Ok(Self::from_bytes(module, target))
            }
            #[cfg(debug_assertions)]
            {
                let blob = build_shader_blob(module, target)?;
                let inner = unsafe {
                    std::slice::from_raw_parts(
                        blob.GetBufferPointer() as *const u8,
                        blob.GetBufferSize(),
                    )
                };
                Ok(Self { inner, _blob: blob })
            }
        }

        pub(crate) fn as_bytes(&'t self) -> &'t [u8] {
            self.inner
        }

        #[cfg(not(debug_assertions))]
        fn from_bytes(module: ShaderModule, target: ShaderTarget) -> Self {
            let bytes = match module {
                ShaderModule::Quad => match target {
                    ShaderTarget::Vertex => QUAD_VERTEX_BYTES,
                    ShaderTarget::Fragment => QUAD_FRAGMENT_BYTES,
                },
                ShaderModule::OpaqueQuad => match target {
                    ShaderTarget::Vertex => OPAQUE_QUAD_VERTEX_BYTES,
                    ShaderTarget::Fragment => OPAQUE_QUAD_FRAGMENT_BYTES,
                },
                ShaderModule::Shadow => match target {
                    ShaderTarget::Vertex => SHADOW_VERTEX_BYTES,
                    ShaderTarget::Fragment => SHADOW_FRAGMENT_BYTES,
                },
                ShaderModule::Underline => match target {
                    ShaderTarget::Vertex => UNDERLINE_VERTEX_BYTES,
                    ShaderTarget::Fragment => UNDERLINE_FRAGMENT_BYTES,
                },
                ShaderModule::PathTile => match target {
                    ShaderTarget::Vertex => PATH_TILE_VERTEX_BYTES,
                    ShaderTarget::Fragment => PATH_TILE_FRAGMENT_BYTES,
                },
                ShaderModule::MonochromeSprite => match target {
                    ShaderTarget::Vertex => MONOCHROME_SPRITE_VERTEX_BYTES,
                    ShaderTarget::Fragment => MONOCHROME_SPRITE_FRAGMENT_BYTES,
                },
                ShaderModule::SubpixelSprite => match target {
                    ShaderTarget::Vertex => SUBPIXEL_SPRITE_VERTEX_BYTES,
                    ShaderTarget::Fragment => SUBPIXEL_SPRITE_FRAGMENT_BYTES,
                },
                ShaderModule::PolychromeSprite => match target {
                    ShaderTarget::Vertex => POLYCHROME_SPRITE_VERTEX_BYTES,
                    ShaderTarget::Fragment => POLYCHROME_SPRITE_FRAGMENT_BYTES,
                },
            };
            Self { inner: bytes }
        }
    }

    #[cfg(debug_assertions)]
    pub(super) fn build_shader_blob(entry: ShaderModule, target: ShaderTarget) -> Result<ID3DBlob> {
        unsafe {
            use windows::Win32::Graphics::{
                Direct3D::ID3DInclude, Hlsl::D3D_COMPILE_STANDARD_FILE_INCLUDE,
            };

            let entry = format!(
                "{}_{}\0",
                entry.as_str(),
                match target {
                    ShaderTarget::Vertex => "vertex",
                    ShaderTarget::Fragment => "fragment",
                }
            );
            let target = match target {
                ShaderTarget::Vertex => "vs_4_1\0",
                ShaderTarget::Fragment => "ps_4_1\0",
            };

            let mut compile_blob = None;
            let mut error_blob = None;
            let shader_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("src/shaders.hlsl")
                .canonicalize()?;

            let entry_point = PCSTR::from_raw(entry.as_ptr());
            let target_cstr = PCSTR::from_raw(target.as_ptr());

            // really dirty trick because winapi bindings are unhappy otherwise
            let include_handler = &std::mem::transmute::<usize, ID3DInclude>(
                D3D_COMPILE_STANDARD_FILE_INCLUDE as usize,
            );

            let ret = D3DCompileFromFile(
                &HSTRING::from(shader_path.to_str().unwrap()),
                None,
                include_handler,
                entry_point,
                target_cstr,
                D3DCOMPILE_DEBUG | D3DCOMPILE_SKIP_OPTIMIZATION,
                0,
                &mut compile_blob,
                Some(&mut error_blob),
            );
            if ret.is_err() {
                let Some(error_blob) = error_blob else {
                    return Err(anyhow::anyhow!("{ret:?}"));
                };

                let error_string =
                    std::ffi::CStr::from_ptr(error_blob.GetBufferPointer() as *const i8)
                        .to_string_lossy();
                log::error!("着色器编译错误: {}", error_string);
                return Err(anyhow::anyhow!("编译错误: {}", error_string));
            }
            Ok(compile_blob.unwrap())
        }
    }

    #[cfg(not(debug_assertions))]
    include!(concat!(env!("OUT_DIR"), "/shaders_bytes.rs"));

    #[cfg(debug_assertions)]
    impl ShaderModule {
        pub fn as_str(self) -> &'static str {
            match self {
                ShaderModule::Quad => "quad",
                ShaderModule::OpaqueQuad => "opaque_quad",
                ShaderModule::Shadow => "shadow",
                ShaderModule::Underline => "underline",
                ShaderModule::PathTile => "path_tile",
                ShaderModule::MonochromeSprite => "monochrome_sprite",
                ShaderModule::SubpixelSprite => "subpixel_sprite",
                ShaderModule::PolychromeSprite => "polychrome_sprite",
            }
        }
    }
}
