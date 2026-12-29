#![allow(unsafe_code)]

//! C ABI adapters for the HarmonyOS C++ host bridge (`ohos-app/entry/src/main/cpp`).
//!
//! The app's NAPI bridge uses the poll-based `rune_ohos_*` surface rather than Rune's template
//! callback bridge: open URLs/paths, file dialogs, clipboard callbacks, extended input and
//! lifecycle hooks. These adapters map that surface onto the OHOS `OhosLayerHost` runtime.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::file_dialog::{FileDialogKind, FileDialogOptions};
use crate::{GesturePhase, MagnifyEvent, Mods, PointerMetrics, TouchPhase, WheelEvent};

use super::super::ohos::{ohos_touch_time_secs, wake_ohos_host_now, with_ohos_host};

static OPEN_URLS: OnceLock<Mutex<VecDeque<String>>> = OnceLock::new();
static OPEN_PATHS: OnceLock<Mutex<VecDeque<(i32, String)>>> = OnceLock::new();

struct QueuedDialog {
    id: u64,
    kind: FileDialogKind,
    multiple: bool,
    name: String,
    filters: String,
}

static DIALOGS: OnceLock<Mutex<VecDeque<QueuedDialog>>> = OnceLock::new();

fn open_urls() -> &'static Mutex<VecDeque<String>> {
    OPEN_URLS.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn open_paths() -> &'static Mutex<VecDeque<(i32, String)>> {
    OPEN_PATHS.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn dialogs() -> &'static Mutex<VecDeque<QueuedDialog>> {
    DIALOGS.get_or_init(|| Mutex::new(VecDeque::new()))
}

/// Queues a URL for ArkTS `context.openLink` (called from any thread).
pub fn open_url(url: &str) {
    if url.is_empty() {
        return;
    }
    open_urls().lock().unwrap_or_else(|e| e.into_inner()).push_back(url.to_owned());
    wake_ohos_host_now();
}

/// Queues a path for ArkTS to reveal/open with the system handler (called from any thread).
pub fn reveal_path(path: &std::path::Path) {
    let text = path.to_string_lossy();
    if text.is_empty() {
        return;
    }
    open_paths().lock().unwrap_or_else(|e| e.into_inner()).push_back((1, text.into_owned()));
    wake_ohos_host_now();
}

fn copy_out(src: &[u8], buf: *mut u8, cap: usize, out_len: *mut usize) -> usize {
    let n = src.len().min(cap);
    if !buf.is_null() && n > 0 {
        // SAFETY: caller provides a writable buffer of `cap` bytes.
        unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), buf, n) };
    }
    if !out_len.is_null() {
        // SAFETY: caller provides a writable length out-parameter.
        unsafe { *out_len = n };
    }
    n
}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_poll_open_url(
    buf: *mut u8,
    cap: usize,
    out_len: *mut usize,
) -> i32 {
    let Some(url) = open_urls().lock().unwrap_or_else(|e| e.into_inner()).pop_front() else {
        return 0;
    };
    if copy_out(url.as_bytes(), buf, cap, out_len) == 0 {
        return 0;
    }
    1
}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_poll_open_path(
    out_action: *mut i32,
    buf: *mut u8,
    cap: usize,
    out_len: *mut usize,
) -> i32 {
    let Some((action, path)) = open_paths().lock().unwrap_or_else(|e| e.into_inner()).pop_front()
    else {
        return 0;
    };
    if !out_action.is_null() {
        // SAFETY: caller provides a writable action out-parameter.
        unsafe { *out_action = action };
    }
    if copy_out(path.as_bytes(), buf, cap, out_len) == 0 {
        return 0;
    }
    1
}

/// Queues a document-open/save dialog for the ArkTS poll loop.
pub(crate) fn enqueue_file_dialog(
    id: u64,
    kind: FileDialogKind,
    multiple: bool,
    opts: &FileDialogOptions,
) -> bool {
    let mut lines = Vec::new();
    for (label, exts) in &opts.filters {
        let mut clean = Vec::new();
        for raw in exts {
            if raw.contains('/') {
                continue;
            }
            let e = raw.strip_prefix("*.").unwrap_or(raw).trim_start_matches('.');
            if !e.is_empty() {
                clean.push(e.to_owned());
            }
        }
        if !clean.is_empty() {
            let name = if label.is_empty() { clean.join(",") } else { label.clone() };
            lines.push(format!("{name}|{}", clean.join(",")));
        }
    }
    dialogs().lock().unwrap_or_else(|e| e.into_inner()).push_back(QueuedDialog {
        id,
        kind,
        multiple,
        name: opts.file_name.clone().unwrap_or_default(),
        filters: lines.join("\n"),
    });
    true
}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_poll_file_dialog(
    out_id: *mut u64,
    out_kind: *mut i32,
    out_multiple: *mut i32,
    name_buf: *mut u8,
    name_cap: usize,
    name_len: *mut usize,
    filters_buf: *mut u8,
    filters_cap: usize,
    filters_len: *mut usize,
) -> i32 {
    let Some(req) = dialogs().lock().unwrap_or_else(|e| e.into_inner()).pop_front() else {
        return 0;
    };
    let kind = match req.kind {
        FileDialogKind::Open => 0,
        FileDialogKind::Save => 1,
        FileDialogKind::Folder => 2,
    };
    if !out_id.is_null() {
        // SAFETY: writable out-parameter.
        unsafe { *out_id = req.id };
    }
    if !out_kind.is_null() {
        // SAFETY: writable out-parameter.
        unsafe { *out_kind = kind };
    }
    if !out_multiple.is_null() {
        // SAFETY: writable out-parameter.
        unsafe { *out_multiple = i32::from(req.multiple) };
    }
    copy_out(req.name.as_bytes(), name_buf, name_cap, name_len);
    copy_out(req.filters.as_bytes(), filters_buf, filters_cap, filters_len);
    1
}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_answer_file_dialog(
    id: u64,
    cancelled: i32,
    paths_utf8: *const u8,
    paths_len: usize,
) -> i32 {
    let text = if paths_utf8.is_null() || paths_len == 0 {
        String::new()
    } else {
        // SAFETY: caller passes `paths_len` readable bytes.
        let bytes = unsafe { std::slice::from_raw_parts(paths_utf8, paths_len) };
        String::from_utf8_lossy(bytes).into_owned()
    };
    let paths: Vec<PathBuf> = if cancelled != 0 {
        Vec::new()
    } else {
        text.split('\n').filter(|s| !s.is_empty()).map(PathBuf::from).collect()
    };
    let outcome = if paths.is_empty() {
        Ok(rune_el::file_dialog::DialogAnswer::Handles(None))
    } else {
        Ok(rune_el::file_dialog::DialogAnswer::Handles(Some(
            paths.into_iter().map(rune_el::file_dialog::FileHandle::from_path).collect(),
        )))
    };
    let answered = with_ohos_host(|host| {
        host.with_rt_core_mut(|rt| rt.answer_file_dialog(id, outcome)).is_some()
    })
    .unwrap_or(false);
    wake_ohos_host_now();
    i32::from(answered)
}

// ── Clipboard callbacks ─────────────────────────────────────────────────────────────────────

static CLIP_SET_TEXT: AtomicUsize = AtomicUsize::new(0);
static CLIP_GET_TEXT: AtomicUsize = AtomicUsize::new(0);
static CLIP_SET_IMAGE: AtomicUsize = AtomicUsize::new(0);
static CLIP_GET_IMAGE: AtomicUsize = AtomicUsize::new(0);
static CLIP_REVISION: AtomicU64 = AtomicU64::new(0);
static CLIP_HOOKS: OnceLock<()> = OnceLock::new();

extern "C" fn clip_write_text(
    utf8: *const u8,
    len: usize,
    _html: *const u8,
    _html_len: usize,
    _secret: i32,
) -> i32 {
    let addr = CLIP_SET_TEXT.load(Ordering::Acquire);
    if addr == 0 {
        return -1;
    }
    // SAFETY: registered from C++ with the matching `ClipboardSetCB` signature.
    let f: extern "C" fn(*const u8, usize) = unsafe { std::mem::transmute(addr) };
    f(utf8, len);
    CLIP_REVISION.fetch_add(1, Ordering::AcqRel);
    0
}

extern "C" fn clip_read_text(buf: *mut u8, cap: usize) -> isize {
    let addr = CLIP_GET_TEXT.load(Ordering::Acquire);
    if addr == 0 {
        return -1;
    }
    // SAFETY: registered from C++ with the matching `ClipboardGetCB` signature.
    let f: extern "C" fn(*mut u8, usize) -> isize = unsafe { std::mem::transmute(addr) };
    f(buf, cap)
}

extern "C" fn clip_clear() -> i32 {
    let addr = CLIP_SET_TEXT.load(Ordering::Acquire);
    if addr == 0 {
        return -1;
    }
    // SAFETY: registered from C++ with the matching `ClipboardSetCB` signature.
    let f: extern "C" fn(*const u8, usize) = unsafe { std::mem::transmute(addr) };
    f(std::ptr::null(), 0);
    CLIP_REVISION.fetch_add(1, Ordering::AcqRel);
    0
}

extern "C" fn clip_revision() -> u64 {
    CLIP_REVISION.load(Ordering::Acquire)
}

extern "C" fn clip_available() -> i32 {
    i32::from(CLIP_SET_TEXT.load(Ordering::Acquire) != 0 && CLIP_GET_TEXT.load(Ordering::Acquire) != 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_set_clipboard_callbacks(set_cb: usize, get_cb: usize) {
    CLIP_SET_TEXT.store(set_cb, Ordering::Release);
    CLIP_GET_TEXT.store(get_cb, Ordering::Release);
    if set_cb == 0 || get_cb == 0 {
        return;
    }
    CLIP_HOOKS.get_or_init(|| {
        rune_transfer::clipboard::ohos::register_hooks(rune_transfer::clipboard::ohos::OhosClipboardCbs {
            write_text: clip_write_text,
            read_text: clip_read_text,
            clear: clip_clear,
            revision: clip_revision,
            available: clip_available,
        });
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_set_clipboard_image_callbacks(
    set_img_cb: usize,
    get_img_cb: usize,
) {
    CLIP_SET_IMAGE.store(set_img_cb, Ordering::Release);
    CLIP_GET_IMAGE.store(get_img_cb, Ordering::Release);
}

// ── Extended input ──────────────────────────────────────────────────────────────────────────

fn phase_for_action(action: i32) -> Option<TouchPhase> {
    match action {
        0 => Some(TouchPhase::Started),
        1 => Some(TouchPhase::Ended),
        2 => Some(TouchPhase::Moved),
        3 => Some(TouchPhase::Cancelled),
        _ => None,
    }
}

fn gesture_phase(phase: i32) -> GesturePhase {
    match phase {
        0 => GesturePhase::Began,
        2 | 3 => GesturePhase::Ended,
        _ => GesturePhase::Moved,
    }
}

fn mods_from_mask(mask: u32) -> Mods {
    let shift = mask & 1 != 0;
    let ctrl = mask & 2 != 0;
    Mods { shift, cmd: ctrl, ctrl, alt: mask & 4 != 0, logo: mask & 8 != 0 }
}

fn pen_metrics(pressure: f32, tilt_x: f32, tilt_y: f32) -> Option<PointerMetrics> {
    let mut m = PointerMetrics::new();
    let mut any = false;
    if pressure.is_finite() && pressure > 0.0 {
        m = m.with_pressure(pressure);
        any = true;
    }
    if (tilt_x.is_finite() && tilt_x != 0.0) || (tilt_y.is_finite() && tilt_y != 0.0) {
        m = m.with_tilt(if tilt_x.is_finite() { tilt_x } else { 0.0 }, if tilt_y.is_finite() { tilt_y } else { 0.0 });
        any = true;
    }
    any.then_some(m)
}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_touch_ext(
    action: i32,
    pointer_id: u64,
    x: f32,
    y: f32,
    _time_ns: i64,
    tool_type: i32,
    pressure: f32,
    tilt_x: f32,
    tilt_y: f32,
) {
    let Some(phase) = phase_for_action(action) else { return };
    let pen = tool_type == 2;
    let metrics = pen_metrics(pressure, tilt_x, tilt_y);
    let time = ohos_touch_time_secs();
    with_ohos_host(|host| host.touch_ext(pointer_id, phase, x, y, time, pen, metrics));
}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_pen_hover(
    pointer_id: u64,
    x: f32,
    y: f32,
    tilt_x: f32,
    tilt_y: f32,
) {
    let metrics = pen_metrics(0.0, tilt_x, tilt_y);
    with_ohos_host(|host| host.pen_hover(pointer_id, x, y, metrics));
}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_mouse(action: i32, button: i32, x: f32, y: f32) {
    // Darkline's bridge sends 0=press, 1=release, 2=move; Rune's host uses NDK 1/2/3.
    let ndk = match action {
        0 => 1,
        1 => 2,
        2 => 3,
        _ => return,
    };
    with_ohos_host(|host| host.mouse_event(ndk, button, x, y));
    wake_ohos_host_now();
}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_axis(
    x: f32,
    y: f32,
    dx: f32,
    dy: f32,
    pinch_scale: f32,
    phase: i32,
) {
    let gp = gesture_phase(phase);
    let cancelled = phase == 3;
    if pinch_scale.is_finite() && pinch_scale != 0.0 {
        let ev = MagnifyEvent::new(pinch_scale).at(x, y).phase(gp).cancelled(cancelled);
        with_ohos_host(|host| {
            host.with_rt_core_mut(|rt| rt.magnify_event(ev));
        });
    }
    if (dx.is_finite() && dx != 0.0) || (dy.is_finite() && dy != 0.0) {
        let ev = WheelEvent::new(dx, dy)
            .at(x, y)
            .phase(gp)
            .cancelled(cancelled)
            .precise(true)
            .ticks(None)
            .ticks_x(None);
        with_ohos_host(|host| {
            host.with_rt_core_mut(|rt| rt.wheel_event(ev));
        });
    }
    wake_ohos_host_now();
}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_wheel(
    x: f32,
    y: f32,
    dx: f32,
    dy: f32,
    ticks_x: f32,
    ticks_y: f32,
    phase: i32,
    flags: u32,
    mods_mask: u32,
) {
    let precise = flags & 1 != 0;
    let notch = flags & 2 != 0;
    let momentum = flags & 4 != 0;
    let mut ev = WheelEvent::new(dx, dy)
        .at(x, y)
        .phase(gesture_phase(phase))
        .cancelled(phase == 3)
        .mods(mods_from_mask(mods_mask))
        .precise(precise)
        .notch(notch)
        .momentum(momentum);
    if notch {
        ev = ev.ticks(ticks_y.is_finite().then_some(ticks_y));
        ev = ev.ticks_x(ticks_x.is_finite().then_some(ticks_x));
    } else {
        ev = ev.ticks(None).ticks_x(None);
    }
    with_ohos_host(|host| {
        host.with_rt_core_mut(|rt| rt.wheel_event(ev));
    });
    wake_ohos_host_now();
}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_key(
    action: i32,
    key_code: i32,
    _mods_mask: u32,
    _utf8: *const u8,
    _utf8_len: usize,
) {
    let pressed = action == 0;
    with_ohos_host(|host| {
        host.physical_key(key_code, pressed);
    });
    wake_ohos_host_now();
}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_cursor() -> i32 {
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_open_file(path_utf8: *const u8, len: usize) {
    if path_utf8.is_null() || len == 0 {
        return;
    }
    // SAFETY: caller passes `len` readable bytes.
    let bytes = unsafe { std::slice::from_raw_parts(path_utf8, len) };
    let path = String::from_utf8_lossy(bytes);
    if path.is_empty() {
        return;
    }
    crate::open_url::incoming::receive_files(vec![PathBuf::from(path.as_ref())]);
    wake_ohos_host_now();
}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_drop_hover(_over: i32, _x: f32, _y: f32) {}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_drop_files(_paths: *const u8, _len: usize, _x: f32, _y: f32) {}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_poll_window_title(
    _buf: *mut u8,
    _cap: usize,
    _out_len: *mut usize,
) -> i32 {
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_poll_window_cmd(_out_cmd: *mut i32, _out_arg: *mut i32) -> i32 {
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_set_window_state(_full_screen: i32, _maximized: i32) {}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_request_close() -> i32 {
    1
}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_set_focus(_focused: i32) {}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_on_background() {
    wake_ohos_host_now();
}

#[unsafe(no_mangle)]
pub extern "C" fn rune_ohos_shutdown() {}
