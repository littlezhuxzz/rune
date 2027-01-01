//! Non-generic OpenHarmony layer host pairing a [`LayerHostCore`] with a type-erased
//! [`OhosRuntimeTarget`] so `platform::ohos` can host an erased `AnyWindowSpec` directly.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

use crate::frame::clock::FrameClock;
use crate::frame::compositor::{CompositorArgs, CpuCompositorArgs};
use crate::frame::host_step::Acquire;
use crate::platform::embed_frame::{self, EmbedSurface, EmbedSurfaceHealth};
use crate::platform::ohos_ext::{haptics, input, picker};
use crate::platform::target_hooks::OhosRuntimeTarget;
use crate::raw_window_handle::{RawDisplayHandle, RawWindowHandle};
use crate::render::Gpu;
use crate::render::cpu_boot::{CpuPainter, Scene, Target, attach_text};
use crate::runtime::{AppDriver, Env, RuntimeCore, Waker};
use crate::time::Instant;
use crate::window::Missed;
use crate::{Ime, KeyEvent, TouchPhase};

use super::{EmbedFrame, LayerHostCore, PreparedEmbedFrame};

static OHOS_SHARED_GPU: Mutex<Option<Arc<Gpu>>> = Mutex::new(None);

#[cfg(target_env = "ohos")]
mod ohos_window_ffi {
    use std::ffi::c_void;

    #[repr(C)]
    pub struct Region {
        pub rects: *mut c_void,
        pub rect_number: i32,
    }

    #[repr(C)]
    pub struct BufferHandle {
        pub fd: i32,
        pub width: i32,
        pub stride: i32,
        pub height: i32,
        pub size: i32,
        pub format: i32,
        pub usage: u64,
        pub vir_addr: *mut c_void,
        pub key: i32,
        pub phy_addr: u64,
        pub reserve_fds: u32,
        pub reserve_ints: u32,
    }

    #[link(name = "native_window")]
    unsafe extern "C" {
        pub fn OH_NativeWindow_NativeWindowHandleOpt(window: *mut c_void, code: i32, ...) -> i32;
        pub fn OH_NativeWindow_NativeWindowRequestBuffer(
            window: *mut c_void,
            buffer: *mut *mut c_void,
            fence_fd: *mut i32,
        ) -> i32;
        pub fn OH_NativeWindow_NativeWindowFlushBuffer(
            window: *mut c_void,
            buffer: *mut c_void,
            fence_fd: i32,
            region: Region,
        ) -> i32;
        pub fn OH_NativeWindow_GetBufferHandleFromNative(buffer: *mut c_void) -> *mut BufferHandle;
        pub fn mmap(
            addr: *mut c_void,
            length: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            offset: i64,
        ) -> *mut c_void;
        pub fn munmap(addr: *mut c_void, length: usize) -> i32;
        pub fn close(fd: i32) -> i32;
    }
}

/// Software-rendered OpenHarmony surface used when the Vulkan device is the emulator's host-GPU
/// passthrough, whose express layer cannot bind off-screen images.
struct CpuOhos {
    painter: CpuPainter,
    buffer: Vec<u8>,
    size_px: (u32, u32),
    geometry: Option<(u32, u32)>,
    window: *mut c_void,
    suspended: bool,
    presented: bool,
    clock: FrameClock,
}

impl CpuOhos {
    fn new(window: *mut c_void, size_px: (u32, u32), now: Instant) -> Self {
        Self {
            painter: CpuPainter::new(crate::window::cpu_first::painter_threads()),
            buffer: Vec::new(),
            size_px,
            geometry: None,
            window,
            suspended: size_px.0 == 0 || size_px.1 == 0 || window.is_null(),
            presented: false,
            clock: FrameClock::new(now),
        }
    }

    fn set_size(&mut self, size_px: (u32, u32)) {
        if self.size_px != size_px {
            self.size_px = size_px;
            self.buffer = Vec::new();
            self.painter.forget();
            self.presented = false;
            self.geometry = None;
        }
        self.suspended = size_px.0 == 0 || size_px.1 == 0 || self.window.is_null();
    }

    fn detach(&mut self) {
        self.window = std::ptr::null_mut();
        self.suspended = true;
        self.presented = false;
        self.geometry = None;
        self.painter.forget();
    }

    #[cfg(target_env = "ohos")]
    fn present(&mut self, width: u32, height: u32) -> Result<(), String> {
        use ohos_window_ffi::*;
        if self.window.is_null() {
            return Err("null OHNativeWindow pointer".to_owned());
        }
        let w = i32::try_from(width).map_err(|_| "CPU surface width overflows i32".to_owned())?;
        let h = i32::try_from(height).map_err(|_| "CPU surface height overflows i32".to_owned())?;
        if self.geometry != Some((width, height)) {
            // SET_BUFFER_GEOMETRY = 0, SET_FORMAT = 3 (NATIVEBUFFER_PIXEL_FMT_RGBA_8888 = 12).
            // SAFETY: `self.window` is the live OHNativeWindow owned by the ArkUI XComponent.
            unsafe {
                let _ = OH_NativeWindow_NativeWindowHandleOpt(self.window, 0, w, h);
                let _ = OH_NativeWindow_NativeWindowHandleOpt(self.window, 3, 12i32);
            }
            self.geometry = Some((width, height));
        }
        let mut buffer: *mut c_void = std::ptr::null_mut();
        let mut fence_fd: i32 = -1;
        // SAFETY: `self.window` is live and `buffer`/`fence_fd` are valid out-pointers.
        let rc = unsafe {
            OH_NativeWindow_NativeWindowRequestBuffer(self.window, &mut buffer, &mut fence_fd)
        };
        if rc != 0 || buffer.is_null() {
            if fence_fd >= 0 {
                // SAFETY: received fence fd is owned by us.
                unsafe { close(fence_fd) };
            }
            return Err(format!("OH_NativeWindow_NativeWindowRequestBuffer failed: {rc}"));
        }
        if fence_fd >= 0 {
            // SAFETY: received fence fd is owned by us.
            unsafe { close(fence_fd) };
        }
        // SAFETY: `buffer` is a live OHNativeWindowBuffer returned by RequestBuffer.
        let handle = unsafe { OH_NativeWindow_GetBufferHandleFromNative(buffer) };
        if handle.is_null() {
            // SAFETY: `buffer` is live and must be returned to the queue.
            unsafe {
                let region = Region { rects: std::ptr::null_mut(), rect_number: 0 };
                let _ = OH_NativeWindow_NativeWindowFlushBuffer(self.window, buffer, -1, region);
            }
            return Err("OHNativeWindow buffer handle is null".to_owned());
        }
        // SAFETY: `handle` is a valid BufferHandle while `buffer` is held.
        let hd = unsafe { &*handle };
        let hw = hd.width.max(0) as usize;
        let hh = hd.height.max(0) as usize;
        let stride_raw = hd.stride.max(0) as usize;
        let stride_bytes = if stride_raw >= hw.saturating_mul(4) {
            stride_raw
        } else {
            stride_raw.saturating_mul(4)
        };
        if hw == 0 || hh == 0 || stride_bytes < hw * 4 {
            // SAFETY: `buffer` is live and must be returned to the queue.
            unsafe {
                let region = Region { rects: std::ptr::null_mut(), rect_number: 0 };
                let _ = OH_NativeWindow_NativeWindowFlushBuffer(self.window, buffer, -1, region);
            }
            return Err(format!(
                "OHNativeWindow buffer has invalid geometry {}x{} stride {}",
                hd.width, hd.height, hd.stride
            ));
        }
        let copy_w = (width as usize).min(hw);
        let copy_h = (height as usize).min(hh);
        let needed = stride_bytes.saturating_mul(hh);
        let mut mapped: *mut c_void = std::ptr::null_mut();
        let mut map_len = 0usize;
        let base = if !hd.vir_addr.is_null() {
            hd.vir_addr
        } else if hd.fd >= 0 && hd.size > 0 {
            let len = (hd.size as usize).max(needed);
            // PROT_READ | PROT_WRITE = 3, MAP_SHARED = 1.
            // SAFETY: `hd.fd` is a valid dmabuf/ashmem fd for this window buffer.
            let ptr = unsafe { mmap(std::ptr::null_mut(), len, 3, 1, hd.fd, 0) };
            if ptr.is_null() || ptr as isize == -1 {
                // SAFETY: `buffer` is live and must be returned to the queue.
                unsafe {
                    let region = Region { rects: std::ptr::null_mut(), rect_number: 0 };
                    let _ = OH_NativeWindow_NativeWindowFlushBuffer(self.window, buffer, -1, region);
                    }
                return Err("mmap of OHNativeWindow buffer failed".to_owned());
            }
            mapped = ptr;
            map_len = len;
            ptr
        } else {
            // SAFETY: `buffer` is live and must be returned to the queue.
            unsafe {
                let region = Region { rects: std::ptr::null_mut(), rect_number: 0 };
                let _ = OH_NativeWindow_NativeWindowFlushBuffer(self.window, buffer, -1, region);
            }
            return Err("OHNativeWindow buffer has no CPU mapping".to_owned());
        };
        let src_stride = (width as usize) * 4;
        if self.buffer.len() >= copy_h.saturating_mul(src_stride) && needed >= copy_h.saturating_mul(stride_bytes) {
            // SAFETY: `base` maps at least `needed` bytes and `self.buffer` holds the painted frame.
            unsafe {
                let dst = std::slice::from_raw_parts_mut(base.cast::<u8>(), needed);
                let src = &self.buffer;
                for y in 0..copy_h {
                    let s = &src[y * src_stride..y * src_stride + copy_w * 4];
                    let d = &mut dst[y * stride_bytes..y * stride_bytes + copy_w * 4];
                    for (sp, dp) in s.chunks_exact(4).zip(d.chunks_exact_mut(4)) {
                        dp[0] = sp[2];
                        dp[1] = sp[1];
                        dp[2] = sp[0];
                        dp[3] = sp[3];
                    }
                }
            }
        }
        if !mapped.is_null() {
            // SAFETY: `mapped` came from mmap above.
            unsafe { munmap(mapped, map_len) };
        }
        let region = Region { rects: std::ptr::null_mut(), rect_number: 0 };
        // SAFETY: `self.window` and `buffer` are live; FlushBuffer consumes fenceFd and queues the buffer.
        let rc = unsafe {
            OH_NativeWindow_NativeWindowFlushBuffer(self.window, buffer, -1, region)
        };
        if rc != 0 {
            return Err(format!("OH_NativeWindow_NativeWindowFlushBuffer failed: {rc}"));
        }
        Ok(())
    }
}

fn ohos_raw_handles(
    native_window: *mut c_void,
) -> Result<(RawDisplayHandle, RawWindowHandle), String> {
    use crate::raw_window_handle::{OhosDisplayHandle, OhosNdkWindowHandle};
    let window = NonNull::new(native_window).ok_or_else(|| "null OHNativeWindow pointer".to_owned())?;
    Ok((
        RawDisplayHandle::Ohos(OhosDisplayHandle::new()),
        RawWindowHandle::OhosNdk(OhosNdkWindowHandle::new(window)),
    ))
}

/// # Safety
/// `native_window` must name a live `OHNativeWindow` outliving the returned surface and the call
/// must run on the ArkUI UI thread.
unsafe fn create_ohos_surface(
    instance: &rune_gpu::Instance,
    native_window: *mut c_void,
) -> Result<rune_gpu::Surface<'static>, String> {
    let (display, window) = ohos_raw_handles(native_window)?;
    super::desktop::validate_desktop_handles(display, window)?;
    let target = rune_gpu::SurfaceTargetUnsafe::RawHandle {
        raw_display_handle: Some(display),
        raw_window_handle: window,
    };
    // SAFETY: caller guarantees `(display, window)` name a live native window outliving the surface.
    unsafe { instance.create_surface_unsafe(target) }
        .map_err(|e| format!("create_surface_unsafe(OHOS): {e}"))
}

/// # Safety
/// As [`create_ohos_surface`].
unsafe fn ohos_gpu_and_surface(
    native_window: *mut c_void,
    features: rune_gpu::Features,
) -> Result<(Arc<Gpu>, rune_gpu::Surface<'static>), String> {
    let (display, window) = ohos_raw_handles(native_window)?;
    super::desktop::validate_desktop_handles(display, window)?;
    super::desktop::acquire_or_create_gpu(
        &OHOS_SHARED_GPU,
        |gpu| gpu.is_lost(),
        |gpu| {
            // SAFETY: caller guarantees `native_window` outlives the surface.
            unsafe { create_ohos_surface(&gpu.instance, native_window) }
        },
        |gpu, surface| {
            gpu.adapter.is_surface_supported(surface)
                && crate::render::translucency::serves_features(gpu, features)
        },
        || {
            let instance = Gpu::instance();
            // SAFETY: caller guarantees `native_window` outlives the surface.
            let surface = unsafe { create_ohos_surface(&instance, native_window) }?;
            let gpu = Arc::new(Gpu::try_with_features(instance, Some(&surface), features)?);
            Ok((gpu, surface))
        },
    )
}

fn run_with_release<R>(
    rt: &mut dyn OhosRuntimeTarget,
    f: impl FnOnce(&mut RuntimeCore, &mut dyn FnMut()) -> R,
) -> Option<R> {
    let mut f = Some(f);
    let mut out = None;
    rt.with_core_and_release_gpu(&mut |core, release| {
        if let Some(call) = f.take() {
            out = Some(call(core, release));
        }
    });
    out
}

/// Type-erased counterpart of `LayerHost<S>` driving `LayerHostCore` on OpenHarmony.
pub(crate) struct OhosLayerHost {
    core: Option<Box<LayerHostCore>>,
    cpu: Option<CpuOhos>,
    rt: Box<dyn OhosRuntimeTarget>,
    frame_capture: crate::frame::capture::CaptureClient,
    observability: crate::frame::stage::HostObservability,
    stage_seq: u64,
    system_dark: bool,
    clipboard: crate::clipboard::Client,
    _incoming: Option<crate::open_url::incoming::Listeners>,
    incoming_settled: bool,
    key_tracker: input::KeyTracker,
    last_network_gen: u64,
}

impl OhosLayerHost {
    /// Creates the Vulkan/GPU surface for `native_window`, initializes `spec.runtime`'s typed
    /// `Runtime<S>` and returns the host ready for frames. Returns `spec` back in `Err` so a
    /// transient surface/GPU failure can be retried by the caller.
    ///
    /// # Safety
    /// `native_window` must be a valid `OHNativeWindow *` that outlives the attached surface
    /// (call [`Self::detach_surface`] before returning from `OnSurfaceDestroyed`) and every call
    /// must run on the ArkUI UI thread.
    pub(crate) unsafe fn from_ohos_window(
        spec: crate::platform::target_hooks::ErasedOhosSpec,
        native_window: *mut c_void,
        viewport: (f32, f32),
        scale: f32,
        dark: bool,
        wake: Waker,
    ) -> Result<Self, (crate::platform::target_hooks::ErasedOhosSpec, String)> {
        use crate::platform::target_hooks::ErasedOhosSpec;
        let transparent = spec.transparent;
        if std::env::var("READER_GPU").ok().as_deref() == Some("0") {
            // SAFETY: caller upholds `native_window` lifetime and thread contract.
            return unsafe {
                Self::from_ohos_window_cpu(spec, native_window, viewport, scale, dark, wake)
            };
        }
        // SAFETY: caller upholds `native_window` lifetime and thread contract.
        // These two steps borrow only `Copy` fields of `spec`, so on failure `spec` is returned intact.
        let (gpu, surface) = match unsafe { ohos_gpu_and_surface(native_window, spec.compositor_features) } {
            Ok(pair) => pair,
            Err(err) => return Err((spec, err)),
        };
        let (mut core, size, eff_scale, now) = match LayerHostCore::from_gpu_and_surface(
            gpu,
            surface,
            viewport,
            scale,
            spec.wide_color,
            spec.wide_color_blend,
            spec.wide_color_depth,
            transparent,
            spec.frame_latency,
            spec.compositor_features,
        ) {
            Ok(built) => built,
            Err(err) => return Err((spec, String::from(err))),
        };
        let ErasedOhosSpec {
            key,
            color_scheme,
            transparent,
            wide_color,
            wide_color_blend,
            wide_color_depth,
            frame_latency,
            compositor_features,
            runtime,
        } = spec;
        let mut rt = runtime;
        let incoming_sinks = rt.take_mobile_incoming_sinks();
        let eff_dark = color_scheme.effective_dark(crate::ColorScheme::System, dark);
        if let Err(err) = rt.start_runtime(size, Env::new(eff_dark, eff_scale), wake.clone()) {
            return Err((
                ErasedOhosSpec { key, color_scheme, transparent, wide_color, wide_color_blend, wide_color_depth, frame_latency, compositor_features, runtime: rt },
                err,
            ));
        }
        let Some(core_rt) = rt.core_mut() else {
            return Err((
                ErasedOhosSpec { key, color_scheme, transparent, wide_color, wide_color_blend, wide_color_depth, frame_latency, compositor_features, runtime: rt },
                "OHOS runtime failed to start".to_owned(),
            ));
        };
        core_rt.set_window_key(Some(&key));
        core_rt.set_color_scheme(color_scheme);
        core_rt.set_wide_color_depth(wide_color_depth);
        core_rt.set_system_dark(eff_dark);
        core_rt.host.open_urls_natively = true;
        core_rt.host.file_dialogs = true;
        core_rt.host.set_open_url_waker(wake.clone());
        core.configure_runtime(core_rt, now);
        crate::platform::target_hooks::ohos::register_ohos_open_url(
            crate::platform::ohos_ext::links::open_external_url,
        );
        rt.shared_connect(wake.clone());
        rt.announce_created();
        if rt.has_compositor() {
            crate::gpu::register_wgsl_compiler();
        }
        let mut frame_capture = crate::frame::capture::CaptureClient::default();
        frame_capture.connect(wake.clone());
        let mut clipboard = crate::clipboard::Client::default();
        clipboard.connect(wake);
        let incoming = incoming_sinks.map(crate::open_url::incoming::listen_mobile);
        Ok(Self {
            core: Some(core),
            cpu: None,
            rt,
            frame_capture,
            observability: Default::default(),
            stage_seq: 0,
            system_dark: dark,
            clipboard,
            _incoming: incoming,
            incoming_settled: false,
            key_tracker: input::KeyTracker::default(),
            last_network_gen: 0,
        })
    }

    unsafe fn from_ohos_window_cpu(
        spec: crate::platform::target_hooks::ErasedOhosSpec,
        native_window: *mut c_void,
        viewport: (f32, f32),
        scale: f32,
        dark: bool,
        wake: Waker,
    ) -> Result<Self, (crate::platform::target_hooks::ErasedOhosSpec, String)> {
        use crate::platform::target_hooks::ErasedOhosSpec;
        let vp = embed_frame::sanitize_embed_viewport(viewport, scale, 8192);
        let (size, eff_scale) = (vp.logical, vp.scale);
        let now = crate::time::now();
        let ErasedOhosSpec {
            key,
            color_scheme,
            transparent,
            wide_color,
            wide_color_blend,
            wide_color_depth,
            frame_latency,
            compositor_features,
            runtime,
        } = spec;
        let mut rt = runtime;
        let incoming_sinks = rt.take_mobile_incoming_sinks();
        let eff_dark = color_scheme.effective_dark(crate::ColorScheme::System, dark);
        if let Err(err) = rt.start_runtime(size, Env::new(eff_dark, eff_scale), wake.clone()) {
            return Err((
                ErasedOhosSpec { key, color_scheme, transparent, wide_color, wide_color_blend, wide_color_depth, frame_latency, compositor_features, runtime: rt },
                err,
            ));
        }
        let Some(core_rt) = rt.core_mut() else {
            return Err((
                ErasedOhosSpec { key, color_scheme, transparent, wide_color, wide_color_blend, wide_color_depth, frame_latency, compositor_features, runtime: rt },
                "OHOS runtime failed to start".to_owned(),
            ));
        };
        core_rt.set_window_key(Some(&key));
        core_rt.set_color_scheme(color_scheme);
        core_rt.set_wide_color_depth(wide_color_depth);
        core_rt.set_system_dark(eff_dark);
        core_rt.host.open_urls_natively = true;
        core_rt.host.file_dialogs = true;
        core_rt.host.set_open_url_waker(wake.clone());
        core_rt.set_os_drag(false);
        core_rt.set_pointer_lock_supported(false);
        core_rt.set_outline_gliding(false);
        core_rt.set_transparent(transparent);
        if transparent {
            core_rt.set_subpixel_order(crate::text::SubpixelOrder::Flat);
        }
        core_rt.wall_start = Some(now);
        core_rt.frame.set_record_events(false);
        core_rt.set_viewport(size, eff_scale);
        crate::platform::target_hooks::ohos::register_ohos_open_url(
            crate::platform::ohos_ext::links::open_external_url,
        );
        rt.shared_connect(wake.clone());
        rt.announce_created();
        let mut frame_capture = crate::frame::capture::CaptureClient::default();
        frame_capture.connect(wake.clone());
        let mut clipboard = crate::clipboard::Client::default();
        clipboard.connect(wake);
        let incoming = incoming_sinks.map(crate::open_url::incoming::listen_mobile);
        let cpu = CpuOhos::new(native_window, vp.px, now);
        Ok(Self {
            core: None,
            cpu: Some(cpu),
            rt,
            frame_capture,
            observability: Default::default(),
            stage_seq: 0,
            system_dark: dark,
            clipboard,
            _incoming: incoming,
            incoming_settled: false,
            key_tracker: input::KeyTracker::default(),
            last_network_gen: 0,
        })
    }

    /// Reattaches a fresh `OHNativeWindow *` after [`Self::detach_surface`], keeping runtime state.
    ///
    /// # Safety
    /// As [`Self::from_ohos_window`].
    pub(crate) unsafe fn attach_ohos(
        &mut self,
        native_window: *mut c_void,
        viewport: (f32, f32),
        scale: f32,
    ) -> Result<(), String> {
        if let Some(cpu) = self.cpu.as_mut() {
            let vp = embed_frame::sanitize_embed_viewport(viewport, scale, 8192);
            cpu.window = native_window;
            cpu.set_size(vp.px);
            cpu.suspended = vp.suspended || native_window.is_null();
            if let Some(rt) = self.rt.core_mut() {
                rt.set_viewport(vp.logical, vp.scale);
            }
            return Ok(());
        }
        let Some(core) = self.core.as_mut() else {
            return Err("OHOS GPU host missing".to_owned());
        };
        if core.gpu.is_lost() {
            // SAFETY: caller upholds the native window lifetime contract.
            return unsafe { self.recover_ohos_gpu(native_window, viewport, scale) };
        }
        let surface = unsafe { create_ohos_surface(&core.gpu.instance, native_window) }?;
        if !core.gpu.adapter.is_surface_supported(&surface) {
            return Err("OHOS GPU adapter does not support this native window surface".to_owned());
        }
        core.detach_surface();
        let rt_core = self
            .rt
            .core_mut()
            .ok_or_else(|| "OHOS runtime is not started".to_owned())?;
        core.attach_surface(
            rt_core,
            surface,
            viewport,
            scale,
            "OHOS native window has no supported wgpu surface configuration",
        )
    }

    /// Recreates the GPU device, renderer, and surface after a lost Vulkan device while keeping
    /// the app's runtime and state, invalidating device-resident GPU caches.
    ///
    /// # Safety
    /// As [`Self::from_ohos_window`].
    pub(crate) unsafe fn recover_ohos_gpu(
        &mut self,
        native_window: *mut c_void,
        viewport: (f32, f32),
        scale: f32,
    ) -> Result<(), String> {
        if native_window.is_null() {
            return Err("null OHNativeWindow for OHOS GPU recovery".to_owned());
        }
        // `ohos_gpu_and_surface` passes `gpu.is_lost()` to `acquire_or_create_gpu`, evicting the
        // lost device from `OHOS_SHARED_GPU` and building a fresh `Gpu` and surface.
        let features = self.core.as_ref().map_or(rune_gpu::Features::empty(), |c| c.requested_features);
        let (gpu, surface) = unsafe { ohos_gpu_and_surface(native_window, features) }?;
        if gpu.is_lost() {
            return Err("recreated OHOS GPU device is already lost".to_owned());
        }
        let Some(old_core) = self.core.as_ref() else {
            return Err("OHOS GPU host missing".to_owned());
        };
        let (mut new_core, size, eff_scale, now) = LayerHostCore::from_gpu_and_surface(
            gpu,
            surface,
            viewport,
            scale,
            old_core.wide_color,
            old_core.wide_color_blend,
            old_core.wide_color_depth,
            old_core.transparent,
            old_core.frame_latency,
            features,
        )
        .map_err(String::from)?;
        self.rt.release_compositor_gpu();
        {
            let Some(rt_core) = self.rt.core_mut() else {
                return Err("OHOS runtime is not started".to_owned());
            };
            new_core.configure_runtime(rt_core, now);
            rt_core.invalidate_text_atlas();
            rt_core.images.invalidate();
            rt_core.set_viewport(size, eff_scale);
        }
        if let Some(core) = self.core.as_mut() {
            std::mem::swap(&mut core.clock, &mut new_core.clock);
        }
        self.core = Some(new_core);
        Ok(())
    }

    pub(crate) fn gpu_is_lost(&self) -> bool {
        self.core.as_ref().is_some_and(|core| core.gpu.is_lost())
    }

    pub(crate) fn set_system_dark(&mut self, dark: bool) {
        self.system_dark = dark;
        if let Some(core) = self.rt.core_mut() {
            let eff = core.effective_color_scheme().is_dark(dark);
            core.set_system_dark(eff);
        }
    }

    pub(crate) fn set_shared_visible(&mut self, visible: bool) {
        if !visible {
            self.key_tracker.release_all();
        }
        self.rt.set_shared_visible(visible);
    }

    pub(crate) fn has_surface(&self) -> bool {
        if let Some(cpu) = &self.cpu {
            return !cpu.window.is_null() && !cpu.suspended;
        }
        self.core.as_ref().is_some_and(|core| core.surface.is_some())
    }

    pub(crate) fn detach_surface(&mut self) {
        if let Some(cpu) = self.cpu.as_mut() {
            cpu.detach();
            return;
        }
        if let Some(core) = self.core.as_mut() {
            core.detach_surface();
        }
    }

    pub(crate) fn resize(&mut self, viewport: (f32, f32), scale: f32) {
        if let Some(cpu) = self.cpu.as_mut() {
            let vp = embed_frame::sanitize_embed_viewport(viewport, scale, 8192);
            cpu.set_size(vp.px);
            cpu.suspended = vp.suspended;
            if let Some(rt) = self.rt.core_mut() {
                rt.set_viewport(vp.logical, vp.scale);
            }
            return;
        }
        let Some(core) = self.core.as_mut() else { return };
        if core.gpu.is_lost() {
            return;
        }
        run_with_release(&mut *self.rt, |rt, release| {
            core.resize(rt, viewport, scale, release);
        });
    }

    pub(crate) fn frame_at(&mut self, at: Instant) -> EmbedFrame {
        if let Some(rt_core) = self.rt.core_mut() {
            self.clipboard.receive_core(rt_core);
            self.frame_capture.receive_core(rt_core);
        }
        self.rt.drain_host_requests(self.system_dark);
        if let Some((status, watch_gen)) =
            crate::platform::ohos_ext::network::pending_network_change(self.last_network_gen)
        {
            self.last_network_gen = watch_gen;
            self.rt.with_driver(
                &mut |core: &mut RuntimeCore, app: &mut dyn AppDriver| {
                    if !core.set_network_status(app, status) {
                        core.notify_network_path_change_with_driver(app);
                    }
                },
            );
        }
        if self.cpu.is_some() {
            let out = self.frame_at_cpu(at);
            self.flush_frame_services();
            if out.drew {
                self.rt.notify_frame_presented();
                if !self.incoming_settled {
                    self.incoming_settled = true;
                    crate::open_url::incoming::settle();
                }
            }
            return out;
        }
        if !self.has_surface() || self.gpu_is_lost() {
            return EmbedFrame::default();
        }
        let started = crate::time::now();
        let mut out = embed_frame::run_embed_frame_at(self, Some(at));
        // `poll`/`tx.wake_at` deadlines live in logical `rt.clock` (sum of frame `dt`s), not in
        // `wall_clock` (monotonic wall elapsed). Using wall-clock here saturated overdue logical
        // deadlines to `0.0`, which the host delay helper parked with no next frame.
        out.wake_after_secs = out.wake_from_clock_secs;
        self.flush_frame_services();
        if out.drew {
            self.rt.report_frame_drawn(crate::time::now(), started, 0.0);
            self.rt.notify_frame_presented();
            if !self.incoming_settled {
                self.incoming_settled = true;
                crate::open_url::incoming::settle();
            }
        }
        EmbedFrame::from(out)
    }

    fn frame_at_cpu(&mut self, at: Instant) -> EmbedFrame {
        let active = self
            .cpu
            .as_ref()
            .is_some_and(|cpu| !cpu.window.is_null() && !cpu.suspended && cpu.size_px.0 > 0 && cpu.size_px.1 > 0);
        if !active {
            return EmbedFrame::default();
        }
        let started = crate::time::now();
        let frame_time = at;
        {
            let Some(rt) = self.rt.core_mut() else { return EmbedFrame::default() };
            if rt.renderer_kind() != crate::RendererKind::Cpu
                || rt.render_tier() != Some(crate::RenderTier::SoftwareCpu)
            {
                attach_text(&mut rt.text.atlas);
                rt.invalidate_text_atlas();
                rt.images.set_gpu_device_key(None);
                rt.images.invalidate();
                rt.invalidate();
                let _ = rt.set_renderer_kind(crate::RendererKind::Cpu);
                let _ = rt.set_render_tier(Some(crate::RenderTier::SoftwareCpu));
                let _ = rt.set_gpu_adapter_info(None);
                let _ = rt.reset_shader_statuses();
                if let Some(cpu) = self.cpu.as_mut() {
                    cpu.painter.forget();
                }
            }
        }
        let Self { cpu, rt, .. } = self;
        let Some(cpu) = cpu.as_mut() else { return EmbedFrame::default() };
        let mut stepped = (false, 0.0, 0.0);
        {
            let _runtime = crate::frame::stage::StageGuard::enter(crate::frame::stage::FrameStage::Runtime);
            rt.with_driver(&mut |core, app| {
                stepped = embed_frame::step_and_flush_at(
                    &mut cpu.clock,
                    core,
                    app,
                    frame_time,
                    started,
                    false,
                    true,
                );
            });
        }
        let (animating, dt, update_ms) = stepped;
        if let Some(core) = rt.core_mut() {
            if core.text.atlas.has_pending_fills() {
                let _glyph = crate::frame::stage::StageGuard::enter(crate::frame::stage::FrameStage::GlyphAtlas);
                let _ = cpu.painter.fill_masks(&mut core.text.atlas);
            }
        }
        let (w, h) = cpu.size_px;
        let Some(byte_len) = usize::try_from(w)
            .ok()
            .and_then(|w| w.checked_mul(usize::try_from(h).ok()?))
            .and_then(|px| px.checked_mul(4))
            .filter(|&n| n <= isize::MAX as usize)
        else {
            return EmbedFrame::default();
        };
        if cpu.buffer.len() != byte_len {
            cpu.buffer.resize(byte_len, 0);
            cpu.painter.forget();
        }
        let transparent = rt.core().is_some_and(|core| core.transparent);
        let lcd = rt.core().is_some_and(|core| !transparent && core.text.atlas.lcd);
        let has_comp = rt.has_compositor();
        let cpu_comp = has_comp && rt.compositor_supports_cpu();
        let stride = (w as usize) * 4;
        let painted = if cpu_comp {
            let first = rt.render_cpu_compositor(CpuCompositorArgs {
                painter: &mut cpu.painter,
                pixels: &mut cpu.buffer,
                size: (w, h),
                stride,
                lcd,
                degraded: false,
                dt,
                update_ms,
            });
            match first.painted {
                Ok(painted) => painted,
                Err(why) if why.is_degradable() => {
                    let deg = rt.render_cpu_compositor(CpuCompositorArgs {
                        painter: &mut cpu.painter,
                        pixels: &mut cpu.buffer,
                        size: (w, h),
                        stride,
                        lcd,
                        degraded: true,
                        dt,
                        update_ms,
                    });
                    match deg.painted {
                        Ok(painted) => painted,
                        Err(_) => return EmbedFrame::default(),
                    }
                }
                Err(_) => return EmbedFrame::default(),
            }
        } else {
            let Some(core) = rt.core() else { return EmbedFrame::default() };
            let mut scene = Scene::new(
                &core.instances,
                &core.text.atlas,
                &core.images,
                (w, h),
                core.clear_color_for([w as f32, h as f32]),
            )
            .lcd(lcd)
            .srgb_blend(core.srgb_blend())
            .fade_stops(core.fade_stops())
            .backdrop_filters(core.backdrop_filters())
            .effect_backdrops(core.effect_backdrops())
            .native_surfaces(!core.surfaces.is_empty())
            .compositor(has_comp)
            .font_smoothing(core.font_smoothing());
            let spatial_nodes = core.spatial_nodes();
            if !spatial_nodes.is_empty() {
                scene = scene.spatial_nodes(spatial_nodes);
            }
            let _encode = crate::frame::stage::StageGuard::enter(crate::frame::stage::FrameStage::Encode);
            match cpu.painter.paint(&scene, &mut Target::new(&mut cpu.buffer, w, h)) {
                Ok(painted) => painted,
                Err(why) if why.is_degradable() => {
                    let degraded = scene.degraded(true);
                    match cpu.painter.paint(&degraded, &mut Target::new(&mut cpu.buffer, w, h)) {
                        Ok(painted) => painted,
                        Err(_) => return EmbedFrame::default(),
                    }
                }
                Err(_) => return EmbedFrame::default(),
            }
        };
        if let Some(core) = rt.core_mut() {
            cpu.painter.sync_resident_caches(&mut core.text.atlas.resident_caches);
            core.record_presented_damage_u32(&painted.rects);
        }
        let present_res = cfg!(target_env = "ohos")
            .then(|| cpu.present(w, h))
            .unwrap_or(Ok(()));
        if present_res.is_err() {
            return EmbedFrame::default();
        }
        cpu.presented = true;
        let submitted = crate::time::now();
        rt.report_frame_drawn(submitted, started, update_ms);
        let (keep_ticking, wake_after_secs) = {
            let Some(core) = rt.core_mut() else { return EmbedFrame::default() };
            cpu.clock.presented_core(core, submitted);
            core.interaction_presented(submitted, None);
            let keep = animating
                || core.tooltip_fading()
                || core.stale()
                || core.has_pending_input()
                || core.has_pending_frame_captures()
                || core.live_pending()
                || core.text.async_fallbacks_ready();
            (keep, embed_frame::wake_from_clock_secs(core))
        };
        let cpu_us = submitted.saturating_duration_since(started).as_micros() as u64;
        EmbedFrame {
            drew: true,
            animating: keep_ticking,
            wake_after_secs,
            cpu_us,
        }
    }

    fn flush_frame_services(&mut self) {
        let (haptic_list, dialogs, file_dialogs) = if let Some(rt_core) = self.rt.core_mut() {
            self.clipboard.flush_core(rt_core);
            let haptic_list = rt_core.host.haptics.take();
            let mut dialogs: Vec<(u64, String)> = Vec::new();
            let mut file_dialogs = Vec::new();
            if let Some((id, opts)) = rt_core.take_photo_picker() {
                dialogs.push((id, picker::photo_request_json(id, &opts)));
            }
            if let Some((id, kind, multiple, opts)) = rt_core.take_file_dialog() {
                dialogs.push((id, picker::file_request_json(id, kind, multiple, &opts)));
                file_dialogs.push((id, kind, multiple, opts));
            }
            (haptic_list, dialogs, file_dialogs)
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };
        if !haptic_list.is_empty() {
            haptics::play_batch(&haptic_list);
        }
        for (id, json) in dialogs {
            if !picker::present_request(&json) {
                if let Some(rt_core) = self.rt.core_mut() {
                    rt_core.answer_file_dialog(id, picker::unavailable_dialog_outcome());
                }
            }
        }
        for (id, kind, multiple, opts) in file_dialogs {
            let json = picker::file_request_json(id, kind, multiple, &opts);
            if !picker::present_request(&json) {
                crate::platform::ohos_ext::bridge_ext::enqueue_file_dialog(id, kind, multiple, &opts);
            }
        }
    }

    pub(crate) fn physical_key(&mut self, code: i32, pressed: bool) -> bool {
        let Some(mapped) = self.key_tracker.process(code, pressed) else {
            return false;
        };
        let mut mapped = Some(mapped);
        self.rt
            .with_driver(&mut |core: &mut RuntimeCore, app: &mut dyn AppDriver| {
                if let Some(m) = mapped.take() {
                    core.physical_key_input_with_modifier(
                        app,
                        m.input,
                        m.key,
                        m.base,
                        m.logical_modifier,
                    );
                }
            });
        true
    }

    pub(crate) fn mouse_event(&mut self, action: i32, button: i32, x: f32, y: f32) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let b = input::pointer_button(button);
        self.rt.with_driver(
            &mut |core: &mut RuntimeCore, app: &mut dyn AppDriver| match action {
                input::MOUSE_PRESS => core.button_down(app, x, y, b),
                input::MOUSE_RELEASE => core.button_up(app, x, y, b),
                input::MOUSE_MOVE => core.pointer_move(app, x, y),
                _ => {}
            },
        );
    }

    pub(crate) fn axis_event(&mut self, x: f32, y: f32, vertical: f64, horizontal: f64) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let (dx, dy) = input::axis_wheel_delta(vertical, horizontal);
        if dx == 0.0 && dy == 0.0 {
            return;
        }
        self.with_rt_core_mut(|rt| rt.wheel_xy(x, y, dx, dy));
    }

    pub(crate) fn touch(&mut self, id: u64, phase: TouchPhase, x: f32, y: f32, time: f64) {
        self.rt.touch(id, phase, x, y, time);
    }

    pub(crate) fn touch_ext(
        &mut self,
        id: u64,
        phase: TouchPhase,
        x: f32,
        y: f32,
        time: f64,
        pen: bool,
        metrics: Option<crate::PointerMetrics>,
    ) {
        self.rt.touch_ext(id, phase, x, y, time, pen, metrics);
    }

    pub(crate) fn pen_hover(
        &mut self,
        id: u64,
        x: f32,
        y: f32,
        metrics: Option<crate::PointerMetrics>,
    ) {
        self.rt.pointer_move_ext(id, x, y, metrics);
    }

    pub(crate) fn key(&mut self, ev: KeyEvent) {
        self.rt.key(ev);
    }

    pub(crate) fn ime(&mut self, ev: Ime) {
        self.rt.ime(ev);
    }

    pub(crate) fn rt_core(&self) -> Option<&RuntimeCore> {
        self.rt.core()
    }

    pub(crate) fn with_rt_core_mut<R>(&mut self, f: impl FnOnce(&mut RuntimeCore) -> R) -> Option<R> {
        self.rt.core_mut().map(f)
    }
}

impl EmbedSurface for OhosLayerHost {
    type Drawable = rune_gpu::SurfaceTexture;
    type Prepared = PreparedEmbedFrame;

    fn suspended(&self) -> bool {
        let Some(core) = self.core.as_ref() else { return true };
        core.suspended
            || core.surface.as_ref().is_none_or(|a| a.config.width == 0 || a.config.height == 0)
    }

    fn scope_frame_stages(&mut self) -> crate::frame::stage::StageScopeGuard {
        let seq = (!self.suspended() && self.observability.wants_stages()).then(|| {
            let seq = self.stage_seq;
            self.stage_seq = self.stage_seq.wrapping_add(1);
            seq
        });
        self.observability.scope_stages(seq)
    }

    fn surface_health_mut(&mut self) -> &mut EmbedSurfaceHealth {
        &mut self.core.as_mut().expect("OHOS GPU core").surface_health
    }
    fn renderer_srgb_blend(&self) -> bool {
        self.core.as_ref().expect("OHOS GPU core").renderer.srgb_blend()
    }

    fn rt_srgb_blend(&self) -> bool {
        self.rt.core().is_some_and(|rt| rt.srgb_blend())
    }

    fn needs_depth_reblend(&self) -> bool {
        let Some(core) = self.core.as_ref() else { return false };
        self.rt.core().is_some_and(|rt| {
            core.wide_color_depth != rt.wide_color_depth()
                && core.surface.as_ref().is_some_and(|a| crate::window::is_wide_color_config(&a.config))
        })
    }

    fn reblend(&mut self) -> bool {
        let Self { core, rt, .. } = self;
        let Some(core) = core.as_mut() else { return false };
        run_with_release(&mut **rt, |rt, release| core.reblend(rt, release)).unwrap_or(false)
    }

    fn acquire(&mut self) -> Acquire<rune_gpu::SurfaceTexture> {
        let Self { core, rt, .. } = self;
        let Some(core) = core.as_mut() else { return Acquire::Missed(Missed::Unconfigured) };
        run_with_release(&mut **rt, |rt, release| core.acquire(rt, release))
            .unwrap_or(Acquire::Missed(Missed::Unconfigured))
    }

    fn take_post_present_redraw(&mut self) -> bool {
        let Some(core) = self.core.as_mut() else { return false };
        std::mem::replace(&mut core.post_present_redraw, false)
    }

    fn prepare(&mut self, drawable: rune_gpu::SurfaceTexture) -> PreparedEmbedFrame {
        let has_comp = self.rt.has_compositor();
        let core = self.core.as_mut().expect("OHOS GPU core");
        let rt_core = self
            .rt
            .core_mut()
            .expect("started OHOS runtime has RuntimeCore");
        core.prepare_draw(rt_core, drawable, has_comp)
    }

    fn compositor_animating(&self) -> bool {
        self.rt.compositor_animating()
    }

    fn render(&mut self, prepared: &mut PreparedEmbedFrame, dt: f64, update_ms: f64) -> bool {
        let has_comp = self.rt.has_compositor();
        let core = self.core.as_mut().expect("OHOS GPU core");
        let animating = if has_comp {
            let args = CompositorArgs {
                device: &core.gpu.device,
                queue: &core.gpu.queue,
                encoder: &mut prepared.encoder,
                target: &prepared.target,
                format: prepared.format,
                size: prepared.size,
                dt,
                update_ms,
                ui: &mut core.renderer,
            };
            self.rt.render_compositor(args)
        } else {
            if let Some(rt_core) = self.rt.core_mut() {
                core.draw_default(rt_core, prepared);
            }
            false
        };
        let Some(rt_core) = self.rt.core_mut() else {
            return animating;
        };
        let captures = rt_core.take_frame_captures();
        if !captures.is_empty() {
            let can_copy = core.surface.as_ref().is_some_and(|a| a.config.usage.contains(rune_gpu::TextureUsages::COPY_SRC));
            let scale = rt_core.env.scale;
            let srgb_blend = rt_core.srgb_blend();
            prepared.capture = crate::frame::capture::encode_gpu_captures(
                &core.gpu.device,
                &mut prepared.encoder,
                &prepared.frame.texture,
                can_copy,
                prepared.format,
                srgb_blend,
                prepared.size,
                scale,
                captures,
                &mut |id, res| self.frame_capture.send(id, res),
            );
        }
        core.damage.finish(&core.renderer);
        animating
    }

    fn submit_and_present(&mut self, prepared: PreparedEmbedFrame) -> Instant {
        let sink = self.frame_capture.sink();
        let Self { core, rt, .. } = self;
        let Some(core) = core.as_mut() else { return crate::time::now() };
        run_with_release(&mut **rt, |rt, release| {
            core.submit_and_present(rt, prepared, sink, release)
        })
        .unwrap_or_else(crate::time::now)
    }

    fn clock_and_rt_mut(&mut self) -> (&mut FrameClock, &mut RuntimeCore) {
        let clock = &mut self.core.as_mut().expect("OHOS GPU core").clock;
        let rt = self
            .rt
            .core_mut()
            .expect("started OHOS runtime has RuntimeCore");
        (clock, rt)
    }

    fn with_driver<R>(&mut self, f: impl FnOnce(&mut FrameClock, &mut RuntimeCore, &mut dyn AppDriver) -> R) -> R {
        let clock = &mut self.core.as_mut().expect("OHOS GPU core").clock;
        let mut f = Some(f);
        let mut out = None;
        self.rt.with_driver(&mut |core, app| {
            if let Some(call) = f.take() {
                out = Some(call(clock, core, app));
            }
        });
        out.expect("OhosRuntimeTarget::with_driver invokes closure once")
    }
}
