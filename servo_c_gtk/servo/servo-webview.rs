//! C ABI wrapper around Servo's [`servo::WebView`].
//!
//! This exposes a small, in-process C API so a GTK widget (or any other C
//! host) can create a Servo webview, drive its event loop, feed it pointer
//! input and receive rendered frames as tightly-packed RGBA8 buffers.
//!
//! # Threading
//!
//! Servo's `Servo`, `WebView` and `RenderingContext` are `Rc`-based and are
//! **not** `Send`/`Sync`. Every function in this module must be called from the
//! same thread that created the handle (the GTK main thread). Calling any of
//! them from another thread is undefined behaviour.
//!
//! # Lifecycle from the C side
//!
//! 1. `servo_webview_new()` — create a handle.
//! 2. `servo_webview_set_frame_ready_callback()` — register a frame sink.
//! 3. `servo_webview_load_uri()` / input / `servo_webview_resize()` as needed.
//! 4. `servo_webview_spin()` — call repeatedly from a GTK tick/timeout source;
//!    the frame-ready callback fires synchronously from inside this call.
//! 5. `servo_webview_free()` — destroy the handle.

use std::cell::{Cell, RefCell};
use std::env;
use std::ffi::{CStr, CString, c_char, c_void};
use std::mem::ManuallyDrop;
use std::path::PathBuf;
use std::ptr;
use std::rc::Rc;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use euclid::Point2D;
use servo::{
    Code, ConsoleLogLevel, Cursor, DeviceIntRect, EmbedderControl, EmbedderControlId, DeviceVector2D, InputEvent, JSValue,
    JavaScriptEvaluationError,
    Key, KeyState, KeyboardEvent, LoadStatus, Location, Modifiers, MouseButton, MouseButtonAction,
    MouseButtonEvent, MouseMoveEvent, NamedKey, NavigationRequest, PrefValue, Preferences, RenderingContext, Scroll,
    Opts, Servo, ServoBuilder, WebView, WebViewBuilder, WebViewDelegate, WebViewPoint, WebViewVector,
};
use url::Url;

/// Loopback HTTP server used to host the PDF.js viewer and local documents over
/// a real HTTP origin (see `servo-pdf-server.h`). It is self-contained: it
/// shares no state with the webview and may be driven from any thread.
#[path = "servo-pdf-server.rs"]
mod pdf_server;

/// Panic reporting and opt-in file logging. Exists because on Windows a
/// failing embedder produces no visible output at all -- see the module docs.
#[path = "servo-diagnostics.rs"]
mod diagnostics;

/// CPU-only rendering context. Servo's own `SoftwareRenderingContext` still
/// needs an installed GL implementation (Mesa llvmpipe, or ANGLE over D3D11
/// WARP); this one compiles the rasterizer in. See the module docs.
#[path = "servo-swgl-context.rs"]
mod swgl_context;

use swgl_context::SwglRenderingContext;

/// GPU rendering inside a GL context the host already owns (a `GtkGLArea`'s).
/// Used only when the host offers one; see [`servo_webview_new_gl`].
#[path = "servo-host-gl-context.rs"]
mod host_gl_context;

use host_gl_context::{HostGlRenderingContext, ServoGlMakeCurrentCallback};

/// The right-click menu Servo builds, handed to C as an opaque handle.
#[path = "servo-context-menu.rs"]
mod context_menu;

use context_menu::ServoContextMenu;

/// The file dialog an `<input type="file">` asks for, handed to C as an
/// opaque handle.
#[path = "servo-file-picker.rs"]
mod file_picker;

use file_picker::ServoFilePicker;

/// The permission prompts Servo asks the embedder to answer, handed to C as
/// an opaque handle.
#[path = "servo-permission-request.rs"]
mod permission_request;

use permission_request::ServoPermissionRequest;

/// AudioWorklet emulation: the bridge to the JS shim injected into pages.
#[path = "servo-audio-worklet.rs"]
mod audio_worklet;

/// Our servo-media backend: a running Web Audio clock and a microphone the
/// host feeds. See the module docs.
#[path = "servo-media-backend.rs"]
mod media_backend;

/// Called once per rendered frame with a tightly-packed RGBA8 buffer.
///
/// The pointer is only valid for the duration of the call; the host **must**
/// copy the pixels before returning. `width`/`height` are in device pixels and
/// the stride is always `width * 4` bytes.
pub type ServoFrameReadyCallback =
    extern "C" fn(rgba: *const u8, width: u32, height: u32, user_data: *mut c_void);

/// Called once per painted frame on a [`servo_webview_new_gl`] handle. The
/// frame is already in the handle's offscreen framebuffer; the host should
/// schedule a redraw and copy it out with [`servo_webview_gl_blit`].
pub type ServoGlFrameReadyCallback = extern "C" fn(user_data: *mut c_void);

/// Called when the page requests a different cursor. `name` is a
/// NUL-terminated CSS cursor name (e.g. `"pointer"`), valid only for the
/// duration of the call.
pub type ServoCursorChangedCallback =
    extern "C" fn(name: *const c_char, user_data: *mut c_void);

/// Called when the webview's URL changes — navigation, redirect, link
/// activation or history traversal. `url` is a NUL-terminated UTF-8 string,
/// valid only for the duration of the call; copy it before returning.
pub type ServoUrlChangedCallback =
    extern "C" fn(url: *const c_char, user_data: *mut c_void);

/// Called when the page's load status changes. `status` is a
/// `SERVO_LOAD_STATUS_*` value.
pub type ServoLoadStatusChangedCallback = extern "C" fn(status: u32, user_data: *mut c_void);

/// `SERVO_LOAD_STATUS_*` values, part of the ABI; keep in sync with
/// `servo-webview.h`.
mod servo_load_status {
    pub const STARTED: u32 = 0;
    pub const HEAD_PARSED: u32 = 1;
    pub const COMPLETE: u32 = 2;
    pub const STOPPED: u32 = 3;
}

fn load_status_to_c(status: LoadStatus) -> u32 {
    match status {
        LoadStatus::Started => servo_load_status::STARTED,
        LoadStatus::HeadParsed => servo_load_status::HEAD_PARSED,
        LoadStatus::Complete => servo_load_status::COMPLETE,
        LoadStatus::Stopped => servo_load_status::STOPPED,
    }
}

/// Asked before the page navigates somewhere -- link, `location` assignment,
/// form submission. `url` is a NUL-terminated UTF-8
/// string valid only for the call. Return `true` to let the navigation
/// proceed, `false` to cancel it.
pub type ServoNavigationRequestCallback =
    extern "C" fn(url: *const c_char, user_data: *mut c_void) -> bool;

/// Called when the page wants a context menu shown. The host owns `menu` and
/// must finish it with exactly one of `servo_context_menu_select` or
/// `servo_context_menu_dismiss`, now or later. `x`, `y`, `width`, `height`
/// (device pixels) are the area of the element that was clicked.
pub type ServoContextMenuCallback = extern "C" fn(
    menu: *mut ServoContextMenu,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    user_data: *mut c_void,
);

/// Called when Servo withdraws the context menu it last asked for (e.g. the
/// page navigated). The host should close it; finishing the menu afterwards is
/// still required and simply has no effect.
pub type ServoContextMenuHiddenCallback = extern "C" fn(user_data: *mut c_void);

/// Called when the page shows a tooltip (`text`, NUL-terminated UTF-8, valid
/// only for the call) or withdraws it (`text` is NULL): the `title` of the
/// element under the pointer (or its nearest ancestor with one), else an
/// image's `alt` text.
pub type ServoTooltipCallback = extern "C" fn(text: *const c_char, user_data: *mut c_void);

/// Called when the page's title changes. `title` is NUL-terminated UTF-8,
/// valid only for the call, or NULL when the page has no title.
pub type ServoTitleChangedCallback = extern "C" fn(title: *const c_char, user_data: *mut c_void);

/// Called when the session history changes: whether there is an entry to go
/// back to and one to go forward to.
pub type ServoHistoryChangedCallback =
    extern "C" fn(can_go_back: bool, can_go_forward: bool, user_data: *mut c_void);

/// Called when the page's favicon changes. `pixels` is `width` x `height`
/// RGBA, 8 bits per channel, not premultiplied, rows `width * 4` bytes apart,
/// valid only for the call. It is NULL (and the size 0) when the page has no
/// favicon, e.g. while a new page loads.
pub type ServoFaviconChangedCallback = extern "C" fn(
    pixels: *const u8,
    width: u32,
    height: u32,
    user_data: *mut c_void,
);

/// Called when the page asks for a permission (microphone, camera,
/// geolocation, ...). The host owns `request` and must finish it with exactly
/// one of `servo_permission_request_allow` or `servo_permission_request_deny`,
/// now or later.
pub type ServoPermissionRequestCallback =
    extern "C" fn(request: *mut ServoPermissionRequest, user_data: *mut c_void);

/// Called when the page wants files chosen (an `<input type="file">` was
/// activated). The host owns `picker` and must finish it with exactly one of
/// `servo_file_picker_submit` or `servo_file_picker_dismiss`, now or later.
pub type ServoFilePickerCallback =
    extern "C" fn(picker: *mut ServoFilePicker, user_data: *mut c_void);

/// Called for every `console.*` message logged by the page. `level` is a
/// `SERVO_CONSOLE_*` value and `message` is a NUL-terminated UTF-8 string valid
/// only for the duration of the call.
pub type ServoConsoleMessageCallback =
    extern "C" fn(level: u32, message: *const c_char, user_data: *mut c_void);

/// `SERVO_CONSOLE_*` levels, part of the ABI; keep in sync with
/// `servo-webview.h`.
mod servo_console {
    pub const LOG: u32 = 0;
    pub const DEBUG: u32 = 1;
    pub const INFO: u32 = 2;
    pub const WARN: u32 = 3;
    pub const ERROR: u32 = 4;
    pub const TRACE: u32 = 5;
    pub const DIR: u32 = 6;
    pub const TABLE: u32 = 7;
}

struct ConsoleCallback {
    func: ServoConsoleMessageCallback,
    user_data: *mut c_void,
}

struct FrameCallback {
    func: ServoFrameReadyCallback,
    user_data: *mut c_void,
}

struct GlFrameCallback {
    func: ServoGlFrameReadyCallback,
    user_data: *mut c_void,
}

struct CursorCallback {
    func: ServoCursorChangedCallback,
    user_data: *mut c_void,
}

struct LoadStatusCallback {
    func: ServoLoadStatusChangedCallback,
    user_data: *mut c_void,
}

struct NavigationCallback {
    func: ServoNavigationRequestCallback,
    user_data: *mut c_void,
}

struct ContextMenuCallbacks {
    show: ServoContextMenuCallback,
    hide: Option<ServoContextMenuHiddenCallback>,
    user_data: *mut c_void,
}

struct PermissionRequestCallback {
    func: ServoPermissionRequestCallback,
    user_data: *mut c_void,
}

struct TooltipCallback {
    func: ServoTooltipCallback,
    user_data: *mut c_void,
}

struct TitleCallback {
    func: ServoTitleChangedCallback,
    user_data: *mut c_void,
}

struct HistoryCallback {
    func: ServoHistoryChangedCallback,
    user_data: *mut c_void,
}

struct FaviconCallback {
    func: ServoFaviconChangedCallback,
    user_data: *mut c_void,
}

struct FilePickerCallback {
    func: ServoFilePickerCallback,
    user_data: *mut c_void,
}

struct UrlCallback {
    func: ServoUrlChangedCallback,
    user_data: *mut c_void,
}

/// Servo delegate that turns presented frames, cursor changes and URL changes
/// into calls into the registered C callbacks.
/// How long the previous page stays on screen while the next one loads, see
/// [`EmbedderDelegate::hold_frames_since`]. Past this, frames of a page that
/// is still loading are shown as they come, so a slow page renders
/// progressively.
const FRAME_HOLD_LIMIT: Duration = Duration::from_millis(500);

struct EmbedderDelegate {
    rendering_context: Rc<dyn RenderingContext>,
    /// Frames stay on the GPU, in the host's GL context: they are announced
    /// through `gl_frame_callback` instead of being read back.
    host_gl: bool,
    frame_callback: RefCell<Option<FrameCallback>>,
    gl_frame_callback: RefCell<Option<GlFrameCallback>>,
    cursor_callback: RefCell<Option<CursorCallback>>,
    url_callback: RefCell<Option<UrlCallback>>,
    load_status_callback: RefCell<Option<LoadStatusCallback>>,
    navigation_callback: RefCell<Option<NavigationCallback>>,
    context_menu_callbacks: RefCell<Option<ContextMenuCallbacks>>,
    /// The context menu last handed to C, so a matching
    /// `hide_embedder_control` can be passed on.
    context_menu_id: Cell<Option<EmbedderControlId>>,
    console_callback: RefCell<Option<ConsoleCallback>>,
    file_picker_callback: RefCell<Option<FilePickerCallback>>,
    permission_callback: RefCell<Option<PermissionRequestCallback>>,
    tooltip_callback: RefCell<Option<TooltipCallback>>,
    title_callback: RefCell<Option<TitleCallback>>,
    favicon_callback: RefCell<Option<FaviconCallback>>,
    history_callback: RefCell<Option<HistoryCallback>>,
    /// The tooltip last handed to C, so a matching `hide_embedder_control`
    /// withdraws it.
    tooltip_id: Cell<Option<EmbedderControlId>>,
    /// Set once the top-level browsing context exists, see
    /// [`EmbedderDelegate::load_when_ready`].
    browsing_context_ready: Cell<bool>,
    /// The latest load requested before that, issued once it exists.
    pending_load: RefCell<Option<Url>>,
    /// Whether a frame has been handed to the host yet.
    has_presented: Cell<bool>,
    /// Set while a navigation away from a shown page is loading. Servo shows
    /// the new document as soon as it is activated, before layout has
    /// anything to draw, so its first frames are just the background: a white
    /// blink before every page. Until the load completes (or
    /// [`FRAME_HOLD_LIMIT`] passes) those frames are not painted, and the host
    /// keeps the previous page on screen.
    hold_frames_since: Cell<Option<Instant>>,
    /// Whether a frame was held back since then, so the completed page has
    /// to be painted rather than wait for its next frame.
    frame_held: Cell<bool>,
}

impl EmbedderDelegate {
    fn new(rendering_context: Rc<dyn RenderingContext>, host_gl: bool) -> Self {
        Self {
            rendering_context,
            host_gl,
            frame_callback: RefCell::new(None),
            gl_frame_callback: RefCell::new(None),
            cursor_callback: RefCell::new(None),
            url_callback: RefCell::new(None),
            load_status_callback: RefCell::new(None),
            navigation_callback: RefCell::new(None),
            context_menu_callbacks: RefCell::new(None),
            context_menu_id: Cell::new(None),
            console_callback: RefCell::new(None),
            file_picker_callback: RefCell::new(None),
            permission_callback: RefCell::new(None),
            tooltip_callback: RefCell::new(None),
            title_callback: RefCell::new(None),
            favicon_callback: RefCell::new(None),
            history_callback: RefCell::new(None),
            tooltip_id: Cell::new(None),
            browsing_context_ready: Cell::new(false),
            pending_load: RefCell::new(None),
            has_presented: Cell::new(false),
            hold_frames_since: Cell::new(None),
            frame_held: Cell::new(false),
        }
    }

    /// Hand a file picker to the host. Without a callback it is dismissed,
    /// so the input simply gets no files -- as before.
    fn show_file_picker(&self, picker: servo::FilePicker) {
        let Some((func, user_data)) = self
            .file_picker_callback
            .borrow()
            .as_ref()
            .map(|c| (c.func, c.user_data))
        else {
            return picker.dismiss();
        };
        let picker = Box::into_raw(Box::new(ServoFilePicker::new(picker)));
        func(picker, user_data);
    }

    /// Hand a tooltip's text to the host, or withdraw it with `None`.
    fn show_tooltip(&self, text: Option<&str>) {
        let Some((func, user_data)) = self
            .tooltip_callback
            .borrow()
            .as_ref()
            .map(|c| (c.func, c.user_data))
        else {
            return;
        };
        match text.map(|text| CString::new(text.replace('\0', " "))) {
            Some(Ok(text)) => func(text.as_ptr(), user_data),
            _ => func(std::ptr::null(), user_data),
        }
    }

    /// A navigation started. The very first page has nothing to keep on
    /// screen, so it shows the background until it paints.
    fn start_holding_frames(&self) {
        if self.has_presented.get() {
            self.hold_frames_since.set(Some(Instant::now()));
            self.frame_held.set(false);
        }
    }

    /// Whether frames are still held back, see [`Self::hold_frames_since`].
    fn holding_frames(&self) -> bool {
        match self.hold_frames_since.get() {
            Some(since) if since.elapsed() < FRAME_HOLD_LIMIT => true,
            Some(_) => {
                self.hold_frames_since.set(None);
                false
            }
            None => false,
        }
    }

    /// Load `url`, or hold it back until the top-level browsing context
    /// exists. The constellation only creates that context when the first
    /// document is activated, and drops a `LoadUrl` that arrives before it
    /// ("LoadUrl for unknown browsing context"), leaving the view on its
    /// initial page.
    fn load_when_ready(&self, webview: &WebView, url: Url) {
        if self.browsing_context_ready.get() {
            webview.load(url);
        } else {
            // Like consecutive loads, only the latest one matters.
            self.pending_load.replace(Some(url));
        }
    }

    /// The constellation reports the history of a webview right after
    /// creating its browsing context, which is what reaches
    /// `notify_url_changed` first.
    fn mark_browsing_context_ready(&self, webview: &WebView) {
        if self.browsing_context_ready.replace(true) {
            return;
        }
        if let Some(url) = self.pending_load.take() {
            webview.load(url);
        }
    }

    /// Hand a load status to the C callback, if one is registered.
    fn report_load_status(&self, status: LoadStatus) {
        let Some(cb) = self
            .load_status_callback
            .borrow()
            .as_ref()
            .map(|c| (c.func, c.user_data))
        else {
            return;
        };
        (cb.0)(load_status_to_c(status), cb.1);
    }

    /// Paint the current frame and hand it to the host.
    fn present_frame(&self, webview: &WebView) {
        self.has_presented.set(true);

        if self.host_gl {
            // Painted into the offscreen framebuffer; the host blits it from
            // its own render handler, so there is nothing to read back.
            webview.paint();
            self.rendering_context.present();

            let cb = self
                .gl_frame_callback
                .borrow()
                .as_ref()
                .map(|c| (c.func, c.user_data));
            if let Some((func, user_data)) = cb {
                func(user_data);
            }
            return;
        }

        // Paint the frame, read it back, then present. `read_to_image` reads the
        // *back* buffer, which is what `paint()` just wrote; `present()` swaps it
        // out (with `PreserveBuffer::No`), so reading must happen *before*
        // presenting or we capture the stale, swapped-in buffer instead.
        let size = self.rendering_context.size2d().to_i32();
        let viewport_rect = DeviceIntRect::from_origin_and_size(Point2D::origin(), size);

        webview.paint();

        let image = self.rendering_context.read_to_image(viewport_rect);
        self.rendering_context.present();

        let Some(image) = image else {
            return;
        };

        let width = image.width();
        let height = image.height();
        let data = image.into_raw();

        // Copy the callback out before invoking it so the C side may safely
        // re-register a callback from within the call (no RefCell held).
        let cb = self
            .frame_callback
            .borrow()
            .as_ref()
            .map(|c| (c.func, c.user_data));
        if let Some((func, user_data)) = cb {
            func(data.as_ptr(), width, height, user_data);
        }
    }
}

impl WebViewDelegate for EmbedderDelegate {
    fn notify_new_frame_ready(&self, webview: WebView) {
        if self.holding_frames() {
            self.frame_held.set(true);
            return;
        }
        self.present_frame(&webview);
    }

    fn show_console_message(&self, _webview: WebView, level: ConsoleLogLevel, message: String) {
        let Some(cb) = self
            .console_callback
            .borrow()
            .as_ref()
            .map(|c| (c.func, c.user_data))
        else {
            return;
        };
        let level = match level {
            ConsoleLogLevel::Log => servo_console::LOG,
            ConsoleLogLevel::Debug => servo_console::DEBUG,
            ConsoleLogLevel::Info => servo_console::INFO,
            ConsoleLogLevel::Warn => servo_console::WARN,
            ConsoleLogLevel::Error => servo_console::ERROR,
            ConsoleLogLevel::Trace => servo_console::TRACE,
            ConsoleLogLevel::Dir => servo_console::DIR,
            ConsoleLogLevel::Table => servo_console::TABLE,
        };
        // A message containing a NUL cannot be passed on; drop it rather than
        // truncating silently at the NUL.
        if let Ok(message) = CString::new(message) {
            (cb.0)(level, message.as_ptr(), cb.1);
        }
    }

    fn notify_cursor_changed(&self, _webview: WebView, cursor: Cursor) {
        let Some(cb) = self.cursor_callback.borrow().as_ref().map(|c| (c.func, c.user_data))
        else {
            return;
        };
        if let Ok(name) = CString::new(cursor_css_name(cursor)) {
            (cb.0)(name.as_ptr(), cb.1);
        }
    }

    fn show_embedder_control(&self, _webview: WebView, control: EmbedderControl) {
        // Only the context menu, the file picker and tooltips are handled.
        // Every other control (select popups, colour pickers, dialogs) is
        // dropped, which answers it with Servo's default -- as before.
        let menu = match control {
            EmbedderControl::ContextMenu(menu) => menu,
            EmbedderControl::FilePicker(picker) => return self.show_file_picker(picker),
            EmbedderControl::Tooltip(tooltip) => {
                self.tooltip_id.set(Some(tooltip.id));
                return self.show_tooltip(Some(&tooltip.text));
            },
            _ => return,
        };
        let Some((show, user_data)) = self
            .context_menu_callbacks
            .borrow()
            .as_ref()
            .map(|c| (c.show, c.user_data))
        else {
            return menu.dismiss();
        };

        let area = menu.position();
        self.context_menu_id.set(Some(menu.id()));
        let menu = Box::into_raw(Box::new(ServoContextMenu::new(menu)));
        show(
            menu,
            area.min.x,
            area.min.y,
            area.width(),
            area.height(),
            user_data,
        );
    }

    /// Hand the request to the host. Without a callback it is dropped, which
    /// Servo answers with a denial -- as before.
    fn request_permission(&self, webview: WebView, request: servo::PermissionRequest) {
        let Some((func, user_data)) = self
            .permission_callback
            .borrow()
            .as_ref()
            .map(|c| (c.func, c.user_data))
        else {
            return request.deny();
        };
        let url = webview.url().map(|url| url.to_string());
        let request = Box::into_raw(Box::new(ServoPermissionRequest::new(request, url.as_deref())));
        func(request, user_data);
    }

    fn hide_embedder_control(&self, _webview: WebView, control_id: EmbedderControlId) {
        if self.tooltip_id.get() == Some(control_id) {
            self.tooltip_id.set(None);
            return self.show_tooltip(None);
        }
        if self.context_menu_id.get() != Some(control_id) {
            return;
        }
        self.context_menu_id.set(None);
        let hide = self
            .context_menu_callbacks
            .borrow()
            .as_ref()
            .and_then(|c| c.hide.map(|hide| (hide, c.user_data)));
        if let Some((hide, user_data)) = hide {
            hide(user_data);
        }
    }

    fn request_navigation(&self, _webview: WebView, request: NavigationRequest) {
        let Some((func, user_data)) = self
            .navigation_callback
            .borrow()
            .as_ref()
            .map(|c| (c.func, c.user_data))
        else {
            return request.allow();
        };

        // A parsed URL never holds a NUL (it would be percent-encoded), so
        // the fallback is unreachable; it allows, as Servo does unasked.
        let allowed = match CString::new(request.url.as_str()) {
            Ok(url) => func(url.as_ptr(), user_data),
            Err(_) => true,
        };
        if allowed {
            request.allow();
        } else {
            request.deny();
        }
    }

    fn notify_load_status_changed(&self, webview: WebView, status: LoadStatus) {
        match status {
            LoadStatus::Started => self.start_holding_frames(),
            LoadStatus::Complete => {
                if self.hold_frames_since.take().is_some() && self.frame_held.take() {
                    self.present_frame(&webview);
                }
            }
            _ => {}
        }
        self.report_load_status(status);
    }

    fn notify_url_changed(&self, webview: WebView, url: Url) {
        self.mark_browsing_context_ready(&webview);

        let Some(cb) = self.url_callback.borrow().as_ref().map(|c| (c.func, c.user_data))
        else {
            return;
        };
        if let Ok(url) = CString::new(url.as_str()) {
            (cb.0)(url.as_ptr(), cb.1);
        }
    }

    fn notify_page_title_changed(&self, _webview: WebView, title: Option<String>) {
        let Some((func, user_data)) =
            self.title_callback.borrow().as_ref().map(|c| (c.func, c.user_data))
        else {
            return;
        };
        match title.map(|title| CString::new(title.replace('\0', " "))) {
            Some(Ok(title)) => func(title.as_ptr(), user_data),
            _ => func(ptr::null(), user_data),
        }
    }

    fn notify_history_changed(&self, _webview: WebView, entries: Vec<Url>, current: usize) {
        let Some((func, user_data)) =
            self.history_callback.borrow().as_ref().map(|c| (c.func, c.user_data))
        else {
            return;
        };
        func(current > 0, current + 1 < entries.len(), user_data);
    }

    fn notify_favicon_changed(&self, webview: WebView) {
        let Some((func, user_data)) =
            self.favicon_callback.borrow().as_ref().map(|c| (c.func, c.user_data))
        else {
            return;
        };
        // Converted before the call: the callback may re-enter the webview.
        let favicon = webview.favicon().and_then(|image| straight_rgba(&image));
        match favicon {
            Some((pixels, width, height)) => func(pixels.as_ptr(), width, height, user_data),
            None => func(ptr::null(), 0, 0, user_data),
        }
    }
}

/// A favicon as straight (not premultiplied) RGBA8, with its width and
/// height. Servo decodes images to premultiplied pixels; hosts such as
/// GdkPixbuf want them straight. `None` if the data does not fit the size.
fn straight_rgba(image: &servo::Image) -> Option<(Vec<u8>, u32, u32)> {
    use servo::PixelFormat;

    let (width, height) = (image.width, image.height);
    let count = (width as usize).checked_mul(height as usize)?;
    let data = image.data();
    let channels = match image.format {
        PixelFormat::K8 => 1,
        PixelFormat::KA8 => 2,
        PixelFormat::RGB8 => 3,
        PixelFormat::RGBA8 | PixelFormat::BGRA8 => 4,
    };
    if count == 0 || data.len() < count.checked_mul(channels)? {
        return None;
    }
    let unpremultiply = |c: u8, a: u8| match a {
        0 => 0,
        255 => c,
        a => ((c as u32 * 255 + a as u32 / 2) / a as u32).min(255) as u8,
    };
    let mut out = Vec::with_capacity(count * 4);
    for px in data.chunks_exact(channels).take(count) {
        let [r, g, b, a] = match image.format {
            PixelFormat::K8 => [px[0], px[0], px[0], 255],
            PixelFormat::KA8 => [px[0], px[0], px[0], px[1]],
            PixelFormat::RGB8 => [px[0], px[1], px[2], 255],
            PixelFormat::RGBA8 => [px[0], px[1], px[2], px[3]],
            PixelFormat::BGRA8 => [px[2], px[1], px[0], px[3]],
        };
        out.extend_from_slice(&[
            unpremultiply(r, a),
            unpremultiply(g, a),
            unpremultiply(b, a),
            a,
        ]);
    }
    Some((out, width, height))
}

/// Opaque handle handed to C. Owns one webview, its delegate and its rendering
/// context; the Servo instance behind it is shared, see [`shared_servo`].
pub struct ServoWebViewHandle {
    // Declared first so it is dropped first: `WebView`'s drop closes the
    // webview in the constellation and removes its painter (WebRender and the
    // swgl context with it) while the shared instance is still alive.
    webview: WebView,
    /// Injects the AudioWorklet shim. Per webview, not shared: it holds a
    /// `Servo`, and a global one would keep the instance from shutting down.
    _user_content: Rc<servo::UserContentManager>,
    /// The library's side of the AudioWorklet emulation.
    worklet: audio_worklet::WorkletBridge,
    servo: Servo,
    delegate: Rc<EmbedderDelegate>,
    // Kept alive for as long as the webview lives; the delegate also holds a
    // type-erased clone of the same context.
    rendering: Rendering,
}

/// Which rendering context a handle was built with.
enum Rendering {
    /// CPU rasterization; frames reach the host as RGBA buffers.
    Swgl { _context: Rc<SwglRenderingContext> },
    /// GPU rendering in the host's GL context; frames are blitted.
    HostGl(Rc<HostGlRenderingContext>),
}

static INIT: Once = Once::new();

/// Set once the shared Servo instance has been shut down. It is a static, not
/// a thread-local, because what it guards -- `opts`, SpiderMonkey -- is
/// process-global.
static SERVO_SHUT_DOWN: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// The one Servo instance in this process, created by the first
    /// [`servo_webview_new`] and shared by every handle after it.
    ///
    /// A second `ServoBuilder::build()` in the same process cannot work:
    /// `Servo::new` calls `opts::initialize_options`, which is a `OnceLock`
    /// that panics with "Already initialized" (servo-config-0.8.0/opts.rs:279),
    /// and installs the embedder `PipelineNamespace` into a thread-local that
    /// asserts it is empty (servo-base-0.8.0/id.rs:207). Across our `extern
    /// "C"` boundary that panic aborts the host -- so one engine per widget
    /// meant the second tab killed the application. Preferences are
    /// process-global in Servo as well (`servo_config::prefs::set`).
    ///
    /// Servo is built for this: each `WebView` gets its own painter, WebRender
    /// instance and rendering context, and dropping the last `WebView` of a
    /// painter tears all of that down (`servo-paint-0.8.0/paint.rs:601`). Only
    /// the engine core -- constellation, script, network -- is shared.
    ///
    /// The instance is shut down when the last user lets go of it -- the
    /// last handle is freed, or the host releases the hold it took with
    /// [`servo_webview_hold_engine`] -- (see [`release_shared_servo`]), and
    /// it must be: `ServoInner` owns the
    /// `JSEngineSetup` whose drop is `JS_ShutDown`. Left running, SpiderMonkey
    /// is still alive when `exit()` runs its C++ static destructors, and
    /// `~MutexImpl` finds a mutex its helper threads hold, gets EBUSY from
    /// `pthread_mutex_destroy` and aborts -- the application crashes on quit.
    ///
    /// `ManuallyDrop` so that this thread-local has no destructor of its own:
    /// `ServoInner::drop` spins the event loop until the constellation exits,
    /// which must happen from `servo_webview_free`, never from thread-local
    /// teardown while the process is already exiting (on Windows that is
    /// under the loader lock).
    static SHARED_SERVO: RefCell<Option<ManuallyDrop<Servo>>> = const { RefCell::new(None) };

    /// Users of [`SHARED_SERVO`]: handles currently alive, plus holds taken
    /// with [`servo_webview_hold_engine`].
    static LIVE_HANDLES: Cell<usize> = const { Cell::new(0) };

    /// Where the shared instance keeps its cookies, set by
    /// [`servo_webview_set_data_directory`]. Read once, when
    /// [`SHARED_SERVO`] is built; `None` keeps everything in memory.
    static DATA_DIRECTORY: RefCell<Option<PathBuf>> = const { RefCell::new(None) };

    /// Finished [`servo_webview_evaluate_script`] results waiting to be handed
    /// to their C callbacks, which [`servo_webview_spin`] does once Servo's
    /// event loop has returned.
    ///
    /// Servo calls an evaluation's result closure from `finish_evaluation`
    /// while it holds `javascript_evaluator.borrow_mut()`. A C callback that
    /// evaluates the next script right away -- a .NET `await` continues inline
    /// in it -- would borrow the evaluator a second time; that panics with
    /// `BorrowMutError`, and across `extern "C"` the panic aborts the host.
    static SCRIPT_RESULTS: RefCell<Vec<Box<dyn FnOnce()>>> = const { RefCell::new(Vec::new()) };
}

/// Hand the finished script results to their callbacks. Runs outside Servo's
/// event loop, so a callback may evaluate the next script. Results finished by
/// a callback's own work wait for the next spin.
fn deliver_script_results() {
    // `try_with`: during exit the thread-locals are already destroyed when
    // servo_gtk's atexit handler shuts Servo down; results are dropped then.
    let results = SCRIPT_RESULTS
        .try_with(|queue| std::mem::take(&mut *queue.borrow_mut()))
        .unwrap_or_default();
    for deliver in results {
        deliver();
    }
}

/// The process-wide Servo instance, built on first use. See [`SHARED_SERVO`].
///
/// Returns `None` once it has been shut down: neither Servo's options nor
/// SpiderMonkey can be initialised a second time in one process, so after the
/// last user is gone no new webview can be made. Failing here, rather than
/// letting `ServoBuilder::build()` panic across the FFI boundary, keeps the
/// host alive.
fn shared_servo() -> Option<Servo> {
    if SERVO_SHUT_DOWN.load(Ordering::Acquire) {
        return None;
    }
    SHARED_SERVO.with(|cell| {
        let mut cell = cell.borrow_mut();
        let servo = cell.get_or_insert_with(|| {
            diagnostics::trace("building the shared Servo instance");
            let data_directory = DATA_DIRECTORY.with(|dir| dir.borrow().clone());
            let preferences = experimental_preferences(data_directory.as_deref());
            let opts = Opts {
                config_dir: data_directory,
                ..Opts::default()
            };
            // Before the build, which would otherwise install the dummy.
            media_backend::install();
            let servo = ServoBuilder::default()
                .opts(opts)
                .preferences(preferences)
                .build();
            diagnostics::trace("shared Servo instance built");
            ManuallyDrop::new(servo)
        });
        Some(Servo::clone(servo))
    })
}

/// Drop one user's claim on the shared instance -- a handle's, or a hold's --
/// and shut Servo down if it was the last. Call after the handle (and its
/// `WebView`) has been dropped.
fn release_shared_servo() {
    let remaining = LIVE_HANDLES.with(|count| {
        let remaining = count.get().saturating_sub(1);
        count.set(remaining);
        remaining
    });
    if remaining > 0 {
        return;
    }

    // Take it out before dropping: `ServoInner::drop` spins the event loop,
    // and nothing may hold the RefCell while it does.
    let servo = SHARED_SERVO.with(|cell| cell.borrow_mut().take());
    if let Some(servo) = servo {
        SERVO_SHUT_DOWN.store(true, Ordering::Release);
        // The cache lives in memory and only reaches its file when asked;
        // without a data directory there is no file and this does nothing.
        if DATA_DIRECTORY.with(|dir| dir.borrow().is_some()) {
            servo.network_manager().store_http_cache_to_disk();
            diagnostics::trace("HTTP cache stored to disk");
        }
        diagnostics::trace("last user gone, shutting the shared Servo instance down");
        drop(ManuallyDrop::into_inner(servo));
        diagnostics::trace("shared Servo instance shut down");
    }
}

/// Keep the shared Servo instance alive while no webview exists, until the
/// matching [`servo_webview_release_engine`].
///
/// Without a hold, freeing the last handle shuts Servo down, and as it cannot
/// be started again in the same process every later `servo_webview_new*`
/// returns NULL. A host that may close all its webviews and open new ones --
/// a browser window whose last tab was closed -- takes a hold for as long as
/// it runs, and releases it when it quits; Servo then shuts down at that
/// point, or when the last handle is freed if any are still alive.
///
/// It must be released before the process exits: a Servo still running then
/// crashes the application on its way out (see [`SHARED_SERVO`]).
///
/// Holds are counted. Does not build Servo by itself. Returns false, taking
/// no hold, once Servo has been shut down.
#[unsafe(no_mangle)]
pub extern "C" fn servo_webview_hold_engine() -> bool {
    if SERVO_SHUT_DOWN.load(Ordering::Acquire) {
        return false;
    }
    LIVE_HANDLES.with(|count| count.set(count.get() + 1));
    true
}

/// Release a hold taken with [`servo_webview_hold_engine`]. If it was the
/// last user of Servo, Servo shuts down now, which writes the cookies to the
/// data directory and spins the engine until it has exited.
#[unsafe(no_mangle)]
pub extern "C" fn servo_webview_release_engine() {
    release_shared_servo();
}

/// Make the shared Servo instance read its cookies from, and write them back
/// to, `<path>/cookie_jar.json`. NULL turns that off again (the default:
/// cookies only live as long as the process).
///
/// This is Servo's `config_dir`, so the same directory also gets
/// `hsts_list.json`, `auth_cache.json` -- HTTP authentication credentials, in
/// plain text -- and `localstorage.json`. Pick a directory only the user can
/// read. The HTTP cache is kept there too, in `http_cache.sqlite3` (at most
/// 100 MB), written when Servo shuts down.
///
/// Servo reads the files once, when it is built by the first
/// `servo_webview_new*`, and writes them when it shuts down, i.e. when the
/// last handle is freed or the last hold released; a process that exits
/// without that keeps nothing. Options cannot change after that, so this returns false
/// once Servo exists, as well as when `path` is not valid UTF-8 or the
/// directory cannot be created. It is created here, not left to Servo: Servo
/// panics at shutdown if it cannot create the files.
///
/// # Safety
/// `path` must be NULL or a valid NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_set_data_directory(path: *const c_char) -> bool {
    let built = SERVO_SHUT_DOWN.load(Ordering::Acquire)
        || SHARED_SERVO.with(|cell| cell.borrow().is_some());
    if built {
        eprintln!("servo_webview_set_data_directory: Servo is already running");
        return false;
    }

    let directory = if path.is_null() {
        None
    } else {
        let Ok(path) = (unsafe { CStr::from_ptr(path) }).to_str() else {
            eprintln!("servo_webview_set_data_directory: path is not valid UTF-8");
            return false;
        };
        // Absolute, so that it still names the same place if the host changes
        // its working directory before Servo writes the files at shutdown.
        let directory = match std::path::absolute(path) {
            Ok(directory) => directory,
            Err(error) => {
                eprintln!("servo_webview_set_data_directory: {path}: {error}");
                return false;
            }
        };
        if let Err(error) = std::fs::create_dir_all(&directory) {
            eprintln!("servo_webview_set_data_directory: {}: {error}", directory.display());
            return false;
        }
        Some(directory)
    };

    DATA_DIRECTORY.with(|dir| *dir.borrow_mut() = directory);
    true
}

/// One-time, process-global initialisation of the TLS crypto provider. Safe to
/// call repeatedly; only the first call has effect.
///
/// Servo's resource reader is intentionally *not* installed here. As of `servo`
/// 0.2.0 the reader is registered at compile time via `submit_resource_reader!`,
/// and the `servo-default-resources` crate (an unconditional dependency) bakes
/// one in — so a reader is always present and the old runtime `resources::set`
/// API no longer exists. There is no supported way to override it at runtime.
fn ensure_initialized() {
    INIT.call_once(|| {
        // Install a logger first, before the rendering context is built.
        //
        // Everything that knows *why* a frame never arrives reports through the
        // `log` crate: the rendering context, WebRender's renderer and shader
        // setup, the compositor. With no logger installed every one of those
        // messages is discarded, which is what makes a broken embedding look
        // like a slow one. It has to happen here rather than via
        // `Servo::setup_logging()`, because the rendering context -- the thing
        // most likely to fail -- is built before there is a `Servo` to ask.
        //
        // Opt-in via RUST_LOG, and `try_init` rather than `init`: this is a
        // library inside someone else's process, so it must neither log
        // unbidden nor panic over a logger the host installed first.
        //
        // `RUST_LOG=warn` shows why a rendering context could not be built;
        // `RUST_LOG=warn,webrender=debug` adds the renderer's own view -- it
        // should report `Software WebRender` as the GL renderer.
        //
        // SERVO_LOG_FILE redirects all of it to a file, and is the only thing
        // that works on Windows. There, stderr goes nowhere useful: a GUI
        // subsystem process has no console at all, and even a console one
        // loses its output the moment the app is started from Explorer rather
        // than cmd. That is what turns "the engine told you exactly what went
        // wrong" into "it closed and gave no info". Setting SERVO_LOG_FILE is
        // also enough on its own -- no RUST_LOG needed -- defaulting to
        // `warn`, because someone who named a log file wants its contents.
        let log_file = env::var_os("SERVO_LOG_FILE");
        if log_file.is_some() || env::var_os("RUST_LOG").is_some() {
            let env = env_logger::Env::default().default_filter_or("warn");
            let mut builder = env_logger::Builder::from_env(env);
            if let Some(path) = &log_file
                && let Ok(file) = diagnostics::open_log(path)
            {
                builder.target(env_logger::Target::Pipe(Box::new(file)));
            }
            let _ = builder.try_init();
        }

        // Say what this build actually is, before anything can go wrong with
        // it. On Windows a stale libservoshell.dll beside the .exe silently
        // wins over a freshly built one, so "the fix did not work" and "this
        // is not the fixed binary" look identical. The stamp settles it.
        log::warn!(
            "libservoshell {} (built {}s since epoch), swgl CPU rendering, or host GL when offered",
            env!("CARGO_PKG_VERSION"),
            env!("SERVO_BUILD_STAMP"),
        );

        // A panic must never be the last thing that happens silently. Servo
        // runs threads of its own, and a panic on any of them -- or one
        // crossing our `extern "C"` boundary -- aborts the host process; on
        // Windows that is an app that simply vanishes. Record it first.
        diagnostics::install_panic_hook();

        // Servo performs HTTPS itself and expects a default rustls crypto
        // provider to be installed by the embedder. Fail closed is not an
        // option here (it would abort the process), but a duplicate install is
        // harmless, so ignore the result.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

/// Map a Servo [`Cursor`] to its CSS cursor name.
fn cursor_css_name(cursor: Cursor) -> &'static str {
    match cursor {
        Cursor::Default => "default",
        Cursor::Pointer => "pointer",
        Cursor::Text => "text",
        Cursor::Wait => "wait",
        Cursor::Help => "help",
        Cursor::Crosshair => "crosshair",
        Cursor::Move => "move",
        Cursor::EResize => "e-resize",
        Cursor::NeResize => "ne-resize",
        Cursor::NwResize => "nw-resize",
        Cursor::NResize => "n-resize",
        Cursor::SeResize => "se-resize",
        Cursor::SwResize => "sw-resize",
        Cursor::SResize => "s-resize",
        Cursor::WResize => "w-resize",
        Cursor::EwResize => "ew-resize",
        Cursor::NsResize => "ns-resize",
        Cursor::NeswResize => "nesw-resize",
        Cursor::NwseResize => "nwse-resize",
        Cursor::ColResize => "col-resize",
        Cursor::RowResize => "row-resize",
        Cursor::AllScroll => "all-scroll",
        Cursor::ZoomIn => "zoom-in",
        Cursor::ZoomOut => "zoom-out",
        Cursor::Alias => "alias",
        Cursor::Cell => "cell",
        Cursor::Copy => "copy",
        Cursor::ContextMenu => "context-menu",
        Cursor::NoDrop => "no-drop",
        Cursor::NotAllowed => "not-allowed",
        Cursor::Grab => "grab",
        Cursor::Grabbing => "grabbing",
        Cursor::VerticalText => "vertical-text",
        Cursor::Progress => "progress",
        _ => "default",
    }
}

/// Borrow a handle pointer as a reference, returning early on NULL.
///
/// # Safety
/// `ptr` must be NULL or a pointer returned by [`servo_webview_new`] that has
/// not yet been passed to [`servo_webview_free`].
unsafe fn as_handle<'a>(ptr: *mut ServoWebViewHandle) -> Option<&'a ServoWebViewHandle> {
    unsafe { ptr.as_ref() }
}

/// Experimental Web-platform features, gated behind preferences that default to
/// off. Enabling all of these is the equivalent of servoshell's
/// `--enable-experimental-web-platform-features` flag.
///
/// This mirrors the `// feature:`-annotated preferences in `servo-config`'s
/// `prefs.rs` (v0.9.0). Servo exposes no runtime "is experimental" query, so the
/// list is maintained by hand — revisit it when bumping the `servo` dependency.
/// Names are looked up with [`Preferences::exists`] before being set, so an entry
/// that disappears in a future version is skipped rather than panicking.
const EXPERIMENTAL_WEB_PLATFORM_FEATURES: &[&str] = &[
    "dom_webgpu_enabled",
    "dom_adoptedstylesheet_enabled",
    "dom_async_clipboard_enabled",
    "dom_canvas_capture_enabled",
    "dom_cookiestore_enabled",
    "dom_credential_management_enabled",
    "dom_crypto_subtle_enabled",
    "dom_entries_api_enabled",
    "dom_exec_command_enabled",
    "dom_fontface_enabled",
    "dom_gamepad_enabled",
    "dom_geolocation_enabled",
    "dom_wakelock_enabled",
    "dom_indexeddb_enabled",
    "dom_intersection_observer_enabled",
    "dom_navigator_protocol_handlers_enabled",
    "dom_notification_enabled",
    "dom_offscreen_canvas_enabled",
    "dom_permissions_enabled",
    "dom_sanitizer_enabled",
    "dom_storage_manager_api_enabled",
    "dom_serviceworker_enabled",
    "dom_sharedworker_enabled",
    "dom_web_animations_enabled",
    "dom_webgl2_enabled",
    "dom_webrtc_enabled",
    "dom_webrtc_transceiver_enabled",
    "dom_webxr_layers_enabled",
    "dom_visual_viewport_enabled",
    "container_timing_enabled",
    "largest_contentful_paint_enabled",
    "layout_css_columns_enabled",
    "layout_css_font_variations_enabled",
    "layout_css_writing_mode_enabled",
    "mathml_core_enabled",
];

/// The HTTP disk cache inside the data directory, see
/// [`servo_webview_set_data_directory`].
const HTTP_CACHE_FILE: &str = "http_cache.sqlite3";

/// Build the default [`Preferences`] with every experimental Web-platform
/// feature in [`EXPERIMENTAL_WEB_PLATFORM_FEATURES`] turned on, and the HTTP
/// cache kept on disk in `data_directory` if there is one (Servo's default is
/// memory only).
fn experimental_preferences(data_directory: Option<&std::path::Path>) -> Preferences {
    let mut preferences = Preferences::default();
    for name in EXPERIMENTAL_WEB_PLATFORM_FEATURES {
        if Preferences::exists(name) {
            preferences.set_value(name, PrefValue::Bool(true));
        }
    }
    if let Some(file) = data_directory.map(|dir| dir.join(HTTP_CACHE_FILE)).and_then(|file| file.to_str().map(str::to_owned)) {
        if Preferences::exists("network_http_disk_cache") {
            preferences.set_value("network_http_disk_cache", PrefValue::Str(file));
        }
    }
    preferences
}

/// Create a new Servo webview.
///
/// * `width` / `height` — initial surface size in device pixels.
/// * `initial_uri` — the URL to load when the webview is created, or NULL to
///   start on `about:blank`. Prefer passing the initial URL here over calling
///   [`servo_webview_load_uri`] right after creation: Servo creates the
///   top-level browsing context together with this URL, whereas a separate
///   load is held back until that context exists and loads `about:blank`
///   first. Invalid URLs fall back to `about:blank`.
///
/// Returns an owning handle, or NULL on failure. Free it with
/// [`servo_webview_free`].
///
/// # Safety
/// `initial_uri` must be NULL or point to a valid NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_new(
    width: u32,
    height: u32,
    initial_uri: *const c_char,
) -> *mut ServoWebViewHandle {
    ensure_initialized();

    let size = dpi::PhysicalSize::new(width.max(1), height.max(1));
    // This cannot fail for want of a GPU, a driver, a GL implementation or
    // even a display server -- rasterization is all CPU code linked into this
    // library. Only a degenerate size gets here.
    diagnostics::trace(&format!("servo_webview_new: entered, {width}x{height}"));

    let rendering_context = match SwglRenderingContext::new(size) {
        Ok(context) => Rc::new(context),
        Err(error) => {
            eprintln!("servo_webview_new: no rendering context ({error:?}).");
            return ptr::null_mut();
        }
    };

    unsafe {
        new_handle(
            rendering_context.clone(),
            Rendering::Swgl { _context: rendering_context },
            initial_uri,
        )
    }
}

/// Create a Servo webview that renders on the GPU, inside a GL context owned
/// by the host -- a `GtkGLArea`'s.
///
/// The host's context must exist and `make_current` must make it current
/// (for a GtkGLArea: `gtk_gl_area_make_current`, returning whether the area
/// has a context without error). It is called whenever Servo needs GL, from
/// this thread, including during this call and during [`servo_webview_free`],
/// so the context must outlive the handle: free it before the GL area is
/// unrealized.
///
/// Frames are announced through [`servo_webview_set_gl_frame_ready_callback`]
/// and copied out with [`servo_webview_gl_blit`]; the RGBA frame callback is
/// never invoked for such a handle.
///
/// Returns NULL if the context is unusable (no GL library owns it, older than
/// GL 3.2 / GLES 3.0, ...) -- the host should then fall back to
/// [`servo_webview_new`], which needs no GL at all -- or if Servo has already
/// been shut down. The reason is printed to stderr.
///
/// # Safety
/// `initial_uri` must be NULL or a valid NUL-terminated C string. `user_data`
/// is passed verbatim to `make_current` and must stay valid for the lifetime
/// of the handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_new_gl(
    width: u32,
    height: u32,
    initial_uri: *const c_char,
    make_current: Option<ServoGlMakeCurrentCallback>,
    user_data: *mut c_void,
) -> *mut ServoWebViewHandle {
    ensure_initialized();

    let Some(make_current) = make_current else {
        eprintln!("servo_webview_new_gl: make_current is NULL.");
        return ptr::null_mut();
    };

    let size = dpi::PhysicalSize::new(width.max(1), height.max(1));
    diagnostics::trace(&format!("servo_webview_new_gl: entered, {width}x{height}"));

    let rendering_context = match HostGlRenderingContext::new(size, make_current, user_data) {
        Ok(context) => Rc::new(context),
        Err(error) => {
            eprintln!("servo_webview_new_gl: the host GL context is unusable ({error}).");
            return ptr::null_mut();
        }
    };

    unsafe {
        new_handle(
            rendering_context.clone(),
            Rendering::HostGl(rendering_context),
            initial_uri,
        )
    }
}

/// The part of [`servo_webview_new`] and [`servo_webview_new_gl`] that does
/// not depend on the rendering context.
///
/// # Safety
/// `initial_uri` must be NULL or a valid NUL-terminated C string.
unsafe fn new_handle(
    rendering_context: Rc<dyn RenderingContext>,
    rendering: Rendering,
    initial_uri: *const c_char,
) -> *mut ServoWebViewHandle {
    let host_gl = matches!(rendering, Rendering::HostGl(_));
    let initial_url = if initial_uri.is_null() {
        None
    } else {
        unsafe { CStr::from_ptr(initial_uri) }
            .to_str()
            .ok()
            .and_then(|s| Url::parse(s).ok())
    };

    diagnostics::trace("rendering context ready, getting Servo");
    let Some(servo) = shared_servo() else {
        eprintln!(
            "servo_webview_new: Servo has already been shut down in this process \
             (the last webview was freed with no servo_webview_hold_engine() \
             held); it cannot be started again."
        );
        return ptr::null_mut();
    };
    diagnostics::trace("Servo ready, building WebView");

    let delegate = Rc::new(EmbedderDelegate::new(rendering_context.clone(), host_gl));
    let user_content = Rc::new(servo::UserContentManager::new(&servo));
    user_content.add_script(Rc::new(audio_worklet::user_script()));
    let mut builder = WebViewBuilder::new(&servo, rendering_context.clone())
        .delegate(delegate.clone())
        .user_content_manager(user_content.clone());
    if let Some(url) = initial_url {
        builder = builder.url(url);
    }
    let webview = builder.build();
    diagnostics::trace("WebView built");
    // Servo 0.7.0 replaced focus()/blur() with set_focused(bool), and a new
    // WebView already starts with system focus, so this only states intent.
    webview.set_focused(true);
    webview.show();
    diagnostics::trace("servo_webview_new: complete");

    LIVE_HANDLES.with(|count| count.set(count.get() + 1));
    let handle = Box::new(ServoWebViewHandle {
        webview,
        _user_content: user_content,
        worklet: audio_worklet::WorkletBridge::default(),
        servo,
        delegate,
        rendering,
    });
    Box::into_raw(handle)
}

/// Destroy a webview handle. Passing NULL is a no-op.
///
/// Freeing the last handle, with no [`servo_webview_hold_engine`] held,
/// shuts the process-wide Servo instance down (see `SHARED_SERVO`); after
/// that, [`servo_webview_new`] returns NULL.
///
/// # Safety
/// `webview` must be NULL or a pointer from [`servo_webview_new`] that has not
/// already been freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_free(webview: *mut ServoWebViewHandle) {
    if webview.is_null() {
        return;
    }
    drop(unsafe { Box::from_raw(webview) });
    release_shared_servo();
}

/// Register the callback invoked once per painted frame on a
/// [`servo_webview_new_gl`] handle. Pass a NULL `callback` to clear it.
///
/// # Safety
/// `webview` must be a valid handle. `user_data` is stored verbatim and handed
/// back to the callback; its lifetime is the caller's responsibility.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_set_gl_frame_ready_callback(
    webview: *mut ServoWebViewHandle,
    callback: Option<ServoGlFrameReadyCallback>,
    user_data: *mut c_void,
) {
    let Some(handle) = (unsafe { as_handle(webview) }) else {
        return;
    };
    *handle.delegate.gl_frame_callback.borrow_mut() =
        callback.map(|func| GlFrameCallback { func, user_data });
}

/// Copy the last painted frame of a [`servo_webview_new_gl`] handle into the
/// framebuffer currently bound for drawing, scaled to `width` x `height`
/// device pixels. Call it from the GL area's `render` handler, where the
/// host's context is current and the area's framebuffer is bound.
///
/// Returns false, drawing nothing, for a CPU handle.
///
/// # Safety
/// `webview` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_gl_blit(
    webview: *mut ServoWebViewHandle,
    width: u32,
    height: u32,
) -> bool {
    let Some(handle) = (unsafe { as_handle(webview) }) else {
        return false;
    };
    match &handle.rendering {
        Rendering::HostGl(context) => {
            context.blit_to_bound_framebuffer(width, height);
            true
        }
        Rendering::Swgl { .. } => false,
    }
}

/// Fill the framebuffer currently bound for drawing with the white background.
/// Call it from the GL area's `render` handler while there is no webview to
/// blit yet, where the host's context is current and the area's framebuffer is
/// bound; otherwise the area shows its uninitialised, black, buffer.
///
/// Returns false, drawing nothing, if GL could not be resolved for the current
/// context.
#[unsafe(no_mangle)]
pub extern "C" fn servo_webview_gl_clear() -> bool {
    match host_gl_context::clear_bound_framebuffer() {
        Ok(()) => true,
        Err(error) => {
            eprintln!("servo_webview_gl_clear: {error}");
            false
        }
    }
}

/// Register the frame sink invoked once per presented frame. Pass a NULL
/// `callback` to clear it.
///
/// # Safety
/// `webview` must be a valid handle. `user_data` is stored verbatim and handed
/// back to the callback; its lifetime is the caller's responsibility.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_set_frame_ready_callback(
    webview: *mut ServoWebViewHandle,
    callback: Option<ServoFrameReadyCallback>,
    user_data: *mut c_void,
) {
    let Some(handle) = (unsafe { as_handle(webview) }) else {
        return;
    };
    *handle.delegate.frame_callback.borrow_mut() =
        callback.map(|func| FrameCallback { func, user_data });
}

/// Register the cursor-change callback. Pass a NULL `callback` to clear it.
///
/// # Safety
/// `webview` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_set_cursor_changed_callback(
    webview: *mut ServoWebViewHandle,
    callback: Option<ServoCursorChangedCallback>,
    user_data: *mut c_void,
) {
    let Some(handle) = (unsafe { as_handle(webview) }) else {
        return;
    };
    *handle.delegate.cursor_callback.borrow_mut() =
        callback.map(|func| CursorCallback { func, user_data });
}

/// Register the URL-change callback, invoked whenever the webview navigates to a
/// new URL. Pass a NULL `callback` to clear it.
///
/// # Safety
/// `webview` must be a valid handle. `user_data` is stored verbatim and handed
/// back to the callback; its lifetime is the caller's responsibility.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_set_url_changed_callback(
    webview: *mut ServoWebViewHandle,
    callback: Option<ServoUrlChangedCallback>,
    user_data: *mut c_void,
) {
    let Some(handle) = (unsafe { as_handle(webview) }) else {
        return;
    };
    *handle.delegate.url_callback.borrow_mut() =
        callback.map(|func| UrlCallback { func, user_data });
}

/// Register the load-status callback, invoked whenever the page's load status
/// changes: `SERVO_LOAD_STATUS_STARTED` when a navigation begins,
/// `HEAD_PARSED` once `<head>` is parsed, `COMPLETE` once the document and
/// all its subresources have loaded (`document.readyState == "complete"`).
/// Same-document navigations (fragments, `history.pushState`) report nothing.
/// Pass a NULL `callback` to clear it.
///
/// # Safety
/// `webview` must be a valid handle. `user_data` is stored verbatim and handed
/// back to the callback; its lifetime is the caller's responsibility.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_set_load_status_changed_callback(
    webview: *mut ServoWebViewHandle,
    callback: Option<ServoLoadStatusChangedCallback>,
    user_data: *mut c_void,
) {
    let Some(handle) = (unsafe { as_handle(webview) }) else {
        return;
    };
    *handle.delegate.load_status_callback.borrow_mut() =
        callback.map(|func| LoadStatusCallback { func, user_data });
}

/// Register the navigation-request callback, asked before the page navigates
/// (link, `location` assignment, form submission). It decides synchronously:
/// return `true` to allow, `false` to cancel. Navigations the embedder starts
/// itself ([`servo_webview_load_uri`], reload, history traversal), HTTP
/// redirects and an `<iframe>` loading its `src` are not asked about. Without a callback every
/// navigation is allowed.
///
/// The callback runs inside [`servo_webview_spin`] and must not free the
/// handle.
///
/// # Safety
/// `webview` must be a valid handle. `user_data` is stored verbatim and handed
/// back to the callback; its lifetime is the caller's responsibility.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_set_navigation_request_callback(
    webview: *mut ServoWebViewHandle,
    callback: Option<ServoNavigationRequestCallback>,
    user_data: *mut c_void,
) {
    let Some(handle) = (unsafe { as_handle(webview) }) else {
        return;
    };
    *handle.delegate.navigation_callback.borrow_mut() =
        callback.map(|func| NavigationCallback { func, user_data });
}

/// Called when the page starts (`active` true) or stops holding a live
/// microphone track -- what a browser shows as a recording indicator.
pub type ServoMicrophoneCallback = extern "C" fn(active: bool, user_data: *mut c_void);

/// Register the microphone-use callback: `true` while the page holds a live
/// `getUserMedia` audio track, `false` once it stopped them all, navigated
/// away or was closed. Called from `servo_webview_spin`. Pass a NULL
/// `callback` to clear it.
///
/// # Safety
/// `webview` must be a valid handle. `user_data` is stored verbatim and handed
/// back to the callback; its lifetime is the caller's responsibility.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_set_microphone_callback(
    webview: *mut ServoWebViewHandle,
    callback: Option<ServoMicrophoneCallback>,
    user_data: *mut c_void,
) {
    let Some(handle) = (unsafe { as_handle(webview) }) else {
        return;
    };
    // The handle owns the bridge, and the host keeps user_data alive for the
    // handle's lifetime, as for every other callback.
    let user_data = user_data as usize;
    handle.worklet.set_microphone_callback(
        callback.map(|callback| Box::new(move |active| callback(active, user_data as *mut c_void)) as Box<dyn Fn(bool)>),
    );
}

/// Register the permission-request callback, invoked when the page asks for
/// a permission. Pass a NULL `callback` to clear it; requests are then
/// denied unseen.
///
/// # Safety
/// `webview` must be a valid handle. `user_data` is stored verbatim and handed
/// back to the callback; its lifetime is the caller's responsibility.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_set_permission_request_callback(
    webview: *mut ServoWebViewHandle,
    callback: Option<ServoPermissionRequestCallback>,
    user_data: *mut c_void,
) {
    let Some(handle) = (unsafe { as_handle(webview) }) else {
        return;
    };
    *handle.delegate.permission_callback.borrow_mut() =
        callback.map(|func| PermissionRequestCallback { func, user_data });
}

/// Register the file-picker callback, invoked when the page wants files
/// chosen. Pass a NULL `callback` to clear it; pickers are then dismissed
/// unseen, so file inputs get no files.
///
/// # Safety
/// `webview` must be a valid handle. `user_data` is stored verbatim and handed
/// back to the callback; its lifetime is the caller's responsibility.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_set_file_picker_callback(
    webview: *mut ServoWebViewHandle,
    callback: Option<ServoFilePickerCallback>,
    user_data: *mut c_void,
) {
    let Some(handle) = (unsafe { as_handle(webview) }) else {
        return;
    };
    *handle.delegate.file_picker_callback.borrow_mut() =
        callback.map(|func| FilePickerCallback { func, user_data });
}

/// Register the tooltip callback, invoked when the page shows a tooltip and
/// again (with NULL text) when it withdraws it. Pass a NULL `callback` to clear
/// it; tooltips are then not shown.
///
/// # Safety
/// `webview` must be a valid handle. `user_data` is stored verbatim and handed
/// back to the callback; its lifetime is the caller's responsibility.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_set_tooltip_callback(
    webview: *mut ServoWebViewHandle,
    callback: Option<ServoTooltipCallback>,
    user_data: *mut c_void,
) {
    let Some(handle) = (unsafe { as_handle(webview) }) else {
        return;
    };
    *handle.delegate.tooltip_callback.borrow_mut() =
        callback.map(|func| TooltipCallback { func, user_data });
}

/// Register the title callback, invoked whenever the page's title changes
/// (NULL when it has none). Pass a NULL `callback` to clear it.
///
/// # Safety
/// `webview` must be a valid handle. `user_data` is stored verbatim and handed
/// back to the callback; its lifetime is the caller's responsibility.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_set_title_changed_callback(
    webview: *mut ServoWebViewHandle,
    callback: Option<ServoTitleChangedCallback>,
    user_data: *mut c_void,
) {
    let Some(handle) = (unsafe { as_handle(webview) }) else {
        return;
    };
    *handle.delegate.title_callback.borrow_mut() =
        callback.map(|func| TitleCallback { func, user_data });
}

/// Register the favicon callback, invoked whenever the page's favicon changes
/// (with NULL pixels when it has none). Pass a NULL `callback` to clear it.
///
/// # Safety
/// `webview` must be a valid handle. `user_data` is stored verbatim and handed
/// back to the callback; its lifetime is the caller's responsibility.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_set_favicon_changed_callback(
    webview: *mut ServoWebViewHandle,
    callback: Option<ServoFaviconChangedCallback>,
    user_data: *mut c_void,
) {
    let Some(handle) = (unsafe { as_handle(webview) }) else {
        return;
    };
    *handle.delegate.favicon_callback.borrow_mut() =
        callback.map(|func| FaviconCallback { func, user_data });
}

/// Register the history callback, invoked whenever the session history
/// changes with whether going back and going forward are possible. Pass a
/// NULL `callback` to clear it.
///
/// # Safety
/// `webview` must be a valid handle. `user_data` is stored verbatim and handed
/// back to the callback; its lifetime is the caller's responsibility.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_set_history_changed_callback(
    webview: *mut ServoWebViewHandle,
    callback: Option<ServoHistoryChangedCallback>,
    user_data: *mut c_void,
) {
    let Some(handle) = (unsafe { as_handle(webview) }) else {
        return;
    };
    *handle.delegate.history_callback.borrow_mut() =
        callback.map(|func| HistoryCallback { func, user_data });
}

/// Register the context-menu callbacks. `show` receives each menu the page
/// asks for (on a right click); `hide`, which may be NULL, is told when Servo
/// withdraws it. With no `show` callback menus are dismissed unseen.
///
/// # Safety
/// `webview` must be a valid handle. `user_data` is stored verbatim and handed
/// back to the callbacks; its lifetime is the caller's responsibility.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_set_context_menu_callback(
    webview: *mut ServoWebViewHandle,
    show: Option<ServoContextMenuCallback>,
    hide: Option<ServoContextMenuHiddenCallback>,
    user_data: *mut c_void,
) {
    let Some(handle) = (unsafe { as_handle(webview) }) else {
        return;
    };
    *handle.delegate.context_menu_callbacks.borrow_mut() =
        show.map(|show| ContextMenuCallbacks {
            show,
            hide,
            user_data,
        });
}

/// The current load status, a `SERVO_LOAD_STATUS_*` value. A NULL handle
/// reports `SERVO_LOAD_STATUS_COMPLETE` (nothing is loading).
///
/// # Safety
/// `webview` must be NULL or a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_get_load_status(webview: *mut ServoWebViewHandle) -> u32 {
    match unsafe { as_handle(webview) } {
        Some(handle) => load_status_to_c(handle.webview.load_status()),
        None => servo_load_status::COMPLETE,
    }
}

/// Register the console-message callback, invoked for every `console.*` call
/// made by the page. Pass a NULL `callback` to clear it.
///
/// # Safety
/// `webview` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_set_console_message_callback(
    webview: *mut ServoWebViewHandle,
    callback: Option<ServoConsoleMessageCallback>,
    user_data: *mut c_void,
) {
    let Some(handle) = (unsafe { as_handle(webview) }) else {
        return;
    };
    *handle.delegate.console_callback.borrow_mut() =
        callback.map(|func| ConsoleCallback { func, user_data });
}

/// Begin loading `uri`. Invalid URLs are ignored. Requested before the
/// top-level browsing context exists, the load is held back and issued once it
/// does, see [`EmbedderDelegate::load_when_ready`].
///
/// # Safety
/// `webview` must be a valid handle and `uri` a valid NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_load_uri(
    webview: *mut ServoWebViewHandle,
    uri: *const c_char,
) {
    let Some(handle) = (unsafe { as_handle(webview) }) else {
        return;
    };
    if uri.is_null() {
        return;
    }
    if let Ok(uri) = unsafe { CStr::from_ptr(uri) }.to_str() {
        if let Ok(url) = Url::parse(uri) {
            handle.delegate.load_when_ready(&handle.webview, url);
        }
    }
}

/// Reload the current page.
///
/// # Safety
/// `webview` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_reload(webview: *mut ServoWebViewHandle) {
    if let Some(handle) = unsafe { as_handle(webview) } {
        // `WebView::reload` sets the status to `Started` without telling the
        // delegate, and the constellation's own `Started` is then dropped as
        // "unchanged" -- so report it here or the reload would never start.
        let previous = handle.webview.load_status();
        handle.webview.reload();
        handle.delegate.start_holding_frames();
        if previous != LoadStatus::Started {
            handle.delegate.report_load_status(LoadStatus::Started);
        }
    }
}

/// Navigate one entry back in session history.
///
/// # Safety
/// `webview` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_go_back(webview: *mut ServoWebViewHandle) {
    if let Some(handle) = unsafe { as_handle(webview) } {
        let _ = handle.webview.go_back(1);
    }
}

/// Navigate one entry forward in session history.
///
/// # Safety
/// `webview` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_go_forward(webview: *mut ServoWebViewHandle) {
    if let Some(handle) = unsafe { as_handle(webview) } {
        let _ = handle.webview.go_forward(1);
    }
}

/// Resize the webview surface to `width` x `height` device pixels.
///
/// # Safety
/// `webview` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_resize(
    webview: *mut ServoWebViewHandle,
    width: u32,
    height: u32,
) {
    if let Some(handle) = unsafe { as_handle(webview) } {
        handle
            .webview
            .resize(dpi::PhysicalSize::new(width.max(1), height.max(1)));
    }
}

/// Report pointer movement to `(x, y)` in device pixels.
///
/// # Safety
/// `webview` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_pointer_move(
    webview: *mut ServoWebViewHandle,
    x: f64,
    y: f64,
) {
    if let Some(handle) = unsafe { as_handle(webview) } {
        handle
            .webview
            .notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
                WebViewPoint::Device(Point2D::new(x as f32, y as f32)),
            )));
    }
}

/// Report a pointer button press (`pressed != 0`) or release. `button` follows
/// GDK numbering: 1 = left, 2 = middle, 3 = right.
///
/// # Safety
/// `webview` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_pointer_button(
    webview: *mut ServoWebViewHandle,
    button: u32,
    pressed: bool,
    x: f64,
    y: f64,
) {
    let Some(handle) = (unsafe { as_handle(webview) }) else {
        return;
    };
    // GTK numbers buttons 1/2/3; Servo 0.6.0 renamed the variants to the
    // Pointer Events names (`Left`/`Middle`/`Right` became
    // `Primary`/`Auxiliary`/`Secondary`). Same buttons, spec wording.
    let mouse_button = match button {
        2 => MouseButton::Auxiliary,
        3 => MouseButton::Secondary,
        _ => MouseButton::Primary,
    };
    let action = if pressed {
        MouseButtonAction::Down
    } else {
        MouseButtonAction::Up
    };
    handle
        .webview
        .notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(
            action,
            mouse_button,
            WebViewPoint::Device(Point2D::new(x as f32, y as f32)),
        )));
}

/// Scroll by `(dx, dy)` wheel deltas, 20 pixels per unit.
///
/// Kept for existing callers; a toolkit that knows its own scroll step should
/// use [`servo_webview_scroll_pixels`] instead.
///
/// # Safety
/// `webview` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_scroll(
    webview: *mut ServoWebViewHandle,
    dx: f64,
    dy: f64,
    x: f64,
    y: f64,
) {
    // The 20.0 multiplier matches Servo's winit_minimal example.
    unsafe { servo_webview_scroll_pixels(webview, 20.0 * dx, 20.0 * dy, x, y) };
}

/// Scroll by `(dx, dy)` pixels, in the same coordinate space as `(x, y)`.
///
/// # Safety
/// `webview` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_scroll_pixels(
    webview: *mut ServoWebViewHandle,
    dx: f64,
    dy: f64,
    x: f64,
    y: f64,
) {
    if let Some(handle) = unsafe { as_handle(webview) } {
        // Servo scrolls the scrollable area *under the given point*, so this
        // must be where the pointer actually is. A fixed point would scroll
        // whatever happens to sit there — with the PDF.js viewer, a corner
        // point lands on the toolbar and the document never moves.
        handle.webview.notify_scroll_event(
            Scroll::Delta(WebViewVector::Device(DeviceVector2D::new(
                dx as f32, dy as f32,
            ))),
            WebViewPoint::Device(Point2D::new(x as f32, y as f32)),
        );
    }
}

/// Named-key identifiers understood by [`servo_webview_key`]. These mirror the
/// `ServoKey` enum in `servo-webview.h` — keep the two in sync. Values other
/// than `CHARACTER` map to a [`NamedKey`]; `CHARACTER` means "use the Unicode
/// codepoint instead".
mod servo_key {
    pub const CHARACTER: u32 = 0;
    pub const UNIDENTIFIED: u32 = 1;
    pub const ENTER: u32 = 2;
    pub const TAB: u32 = 3;
    pub const BACKSPACE: u32 = 4;
    pub const DELETE: u32 = 5;
    pub const ESCAPE: u32 = 6;
    pub const ARROW_LEFT: u32 = 7;
    pub const ARROW_RIGHT: u32 = 8;
    pub const ARROW_UP: u32 = 9;
    pub const ARROW_DOWN: u32 = 10;
    pub const HOME: u32 = 11;
    pub const END: u32 = 12;
    pub const PAGE_UP: u32 = 13;
    pub const PAGE_DOWN: u32 = 14;
}

/// Modifier bits understood by [`servo_webview_key`]. Mirrors the
/// `SERVO_MODIFIER_*` flags in `servo-webview.h`.
mod servo_modifier {
    pub const SHIFT: u32 = 1 << 0;
    pub const CONTROL: u32 = 1 << 1;
    pub const ALT: u32 = 1 << 2;
    pub const META: u32 = 1 << 3;
}

/// Report a key press (`pressed == true`) or release to the webview.
///
/// * `key` — a `ServoKey` value. Named keys (Enter, Tab, arrows, …) map to the
///   corresponding [`NamedKey`]; `SERVO_KEY_CHARACTER` (0) means the key
///   produced text, carried in `unicode`.
/// * `unicode` — the Unicode codepoint of the typed character when `key` is
///   `SERVO_KEY_CHARACTER`, otherwise ignored (pass 0).
/// * `modifiers` — a bitmask of `SERVO_MODIFIER_*` flags.
///
/// # Safety
/// `webview` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_key(
    webview: *mut ServoWebViewHandle,
    key: u32,
    unicode: u32,
    modifiers: u32,
    pressed: bool,
) {
    let Some(handle) = (unsafe { as_handle(webview) }) else {
        return;
    };

    let logical_key = match key {
        servo_key::ENTER => Key::Named(NamedKey::Enter),
        servo_key::TAB => Key::Named(NamedKey::Tab),
        servo_key::BACKSPACE => Key::Named(NamedKey::Backspace),
        servo_key::DELETE => Key::Named(NamedKey::Delete),
        servo_key::ESCAPE => Key::Named(NamedKey::Escape),
        servo_key::ARROW_LEFT => Key::Named(NamedKey::ArrowLeft),
        servo_key::ARROW_RIGHT => Key::Named(NamedKey::ArrowRight),
        servo_key::ARROW_UP => Key::Named(NamedKey::ArrowUp),
        servo_key::ARROW_DOWN => Key::Named(NamedKey::ArrowDown),
        servo_key::HOME => Key::Named(NamedKey::Home),
        servo_key::END => Key::Named(NamedKey::End),
        servo_key::PAGE_UP => Key::Named(NamedKey::PageUp),
        servo_key::PAGE_DOWN => Key::Named(NamedKey::PageDown),
        servo_key::UNIDENTIFIED => Key::Named(NamedKey::Unidentified),
        // CHARACTER (and any unknown value) falls back to the codepoint, then
        // to Unidentified if it isn't a valid scalar value.
        _ => match char::from_u32(unicode) {
            Some(c) if key == servo_key::CHARACTER => Key::Character(c.to_string()),
            _ => Key::Named(NamedKey::Unidentified),
        },
    };

    let mut mods = Modifiers::empty();
    if modifiers & servo_modifier::SHIFT != 0 {
        mods |= Modifiers::SHIFT;
    }
    if modifiers & servo_modifier::CONTROL != 0 {
        mods |= Modifiers::CONTROL;
    }
    if modifiers & servo_modifier::ALT != 0 {
        mods |= Modifiers::ALT;
    }
    if modifiers & servo_modifier::META != 0 {
        mods |= Modifiers::META;
    }

    let state = if pressed { KeyState::Down } else { KeyState::Up };

    handle
        .webview
        .notify_input_event(InputEvent::Keyboard(KeyboardEvent::new_without_event(
            state,
            logical_key,
            Code::Unidentified,
            Location::Standard,
            mods,
            false, // repeat
            false, // is_composing
        )));
}

/// Pump Servo's event loop once. Call this regularly from a GTK tick/timeout
/// source on the main thread; the frame-ready callback fires from inside it.
///
/// # Safety
/// `webview` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_spin(webview: *mut ServoWebViewHandle) {
    let handle = unsafe { as_handle(webview) };
    if let Some(handle) = &handle {
        handle.servo.spin_event_loop();
    }
    deliver_script_results();
    // After the results: it may evaluate script, which must not happen while
    // Servo's event loop is running a result callback.
    if let Some(handle) = handle {
        handle.worklet.poll(&handle.webview);
    }
}

/// Return the currently loaded URL as a newly-allocated UTF-8 C string, or NULL
/// if none. Free the result with [`servo_string_free`].
///
/// # Safety
/// `webview` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_get_uri(
    webview: *mut ServoWebViewHandle,
) -> *mut c_char {
    let Some(handle) = (unsafe { as_handle(webview) }) else {
        return ptr::null_mut();
    };
    match handle.webview.url() {
        Some(url) => match CString::new(url.as_str()) {
            Ok(cstring) => cstring.into_raw(),
            Err(_) => ptr::null_mut(),
        },
        None => ptr::null_mut(),
    }
}

/// Free a string previously returned by this library (e.g.
/// [`servo_webview_get_uri`]). Passing NULL is a no-op.
///
/// # Safety
/// `string` must be NULL or a pointer returned by this library and not yet
/// freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_string_free(string: *mut c_char) {
    if !string.is_null() {
        drop(unsafe { CString::from_raw(string) });
    }
}

/// Called once when an [`servo_webview_evaluate_script`] evaluation finishes.
///
/// Exactly one of `result_json` / `error` is non-NULL: on success `result_json`
/// is the return value serialized as a JSON string, on failure `error` is a
/// human-readable message. Both pointers are valid only for the duration of the
/// call — copy anything you need before returning.
pub type ServoScriptResultCallback = extern "C" fn(
    result_json: *const c_char,
    error: *const c_char,
    user_data: *mut c_void,
);

/// Convert Servo's [`JSValue`] into a plain [`serde_json::Value`].
///
/// `JSValue` derives serde `Serialize`, but that produces an externally-tagged
/// encoding (e.g. `{"Number":3.0}`); the C side wants the natural JSON shape
/// (`3`, `"foo"`, `[…]`), so map the variants explicitly. Node-reference
/// variants (Element, ShadowRoot, …) carry an opaque id string and are surfaced
/// as that string.
fn jsvalue_to_json(value: &JSValue) -> serde_json::Value {
    use serde_json::Value;
    match value {
        JSValue::Undefined | JSValue::Null => Value::Null,
        JSValue::Boolean(b) => Value::Bool(*b),
        JSValue::Number(n) => serde_json::Number::from_f64(*n)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        JSValue::String(s)
        | JSValue::Element(s)
        | JSValue::ShadowRoot(s)
        | JSValue::Frame(s)
        | JSValue::Window(s) => Value::String(s.clone()),
        JSValue::Array(items) => Value::Array(items.iter().map(jsvalue_to_json).collect()),
        JSValue::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), jsvalue_to_json(v)))
                .collect(),
        ),
    }
}

/// A human-readable, one-line message for a [`JavaScriptEvaluationError`].
fn javascript_error_message(error: &JavaScriptEvaluationError) -> String {
    match error {
        JavaScriptEvaluationError::DocumentNotFound => {
            "the document that would run the script no longer exists".to_string()
        }
        JavaScriptEvaluationError::CompilationFailure => {
            "the script could not be compiled".to_string()
        }
        JavaScriptEvaluationError::EvaluationFailure(info) => match info {
            Some(info) => format!("uncaught exception: {}", info.message),
            None => "the script threw an uncaught exception".to_string(),
        },
        JavaScriptEvaluationError::InternalError => "internal Servo error".to_string(),
        JavaScriptEvaluationError::WebViewNotReady => "the web view is not ready".to_string(),
        JavaScriptEvaluationError::SerializationError(_) => {
            "the result could not be serialized".to_string()
        }
    }
}

/// Evaluate `script` as JavaScript in the webview's top-level browsing context.
///
/// Evaluation is asynchronous: `callback` is invoked exactly once, later, from
/// a [`servo_webview_spin`] call on the same thread, after Servo's event loop
/// has returned -- so the callback may evaluate the next script. On success it
/// receives the return value serialized as a JSON string; on failure it
/// receives an error message. `user_data` is passed back verbatim. A NULL
/// `callback` is a no-op.
///
/// # Safety
/// `webview` must be a valid handle and `script` a valid NUL-terminated C
/// string. `user_data` is stored verbatim and handed back to the callback; the
/// caller owns its lifetime and must keep it valid until the callback fires.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_evaluate_script(
    webview: *mut ServoWebViewHandle,
    script: *const c_char,
    callback: Option<ServoScriptResultCallback>,
    user_data: *mut c_void,
) {
    let Some(handle) = (unsafe { as_handle(webview) }) else {
        return;
    };

    let Some(callback) = callback else {
        return;
    };

    if script.is_null() {
        let error = CString::new("script is NULL").unwrap();
        callback(ptr::null(), error.as_ptr(), user_data);
        return;
    }

    let script = match unsafe { CStr::from_ptr(script) }.to_str() {
        Ok(script) => script,
        Err(_) => {
            let error = CString::new("script is not valid UTF-8").unwrap();
            callback(ptr::null(), error.as_ptr(), user_data);
            return;
        }
    };

    // `evaluate_javascript` converts the &str to an owned String synchronously
    // (before returning), so the borrow does not need to outlive this call. The
    // result closure is 'static and captures only the C function pointer and the
    // opaque user_data. Servo runs it from a later spin_event_loop() on this
    // thread while it still holds the evaluator, so it only queues the result;
    // servo_webview_spin delivers it (see SCRIPT_RESULTS).
    let evaluated = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        handle.webview.evaluate_javascript(script, move |result| {
            let message = match result {
                Ok(value) => {
                    let json = serde_json::to_string(&jsvalue_to_json(&value))
                        .unwrap_or_else(|_| "null".to_string());
                    // A NUL byte in the JSON (only possible inside a string
                    // value) can't be passed as a C string; report it.
                    CString::new(json).map_err(|_| {
                        CString::new("result contained an interior NUL byte").unwrap()
                    })
                }
                Err(err) => Err(CString::new(javascript_error_message(&err))
                    .unwrap_or_else(|_| CString::new("JavaScript evaluation failed").unwrap())),
            };
            // Dropped undelivered only while the process exits (see
            // deliver_script_results).
            let _ = SCRIPT_RESULTS.try_with(|queue| {
                queue.borrow_mut().push(Box::new(move || match message {
                    Ok(json) => callback(json.as_ptr(), ptr::null(), user_data),
                    Err(error) => callback(ptr::null(), error.as_ptr(), user_data),
                }))
            });
        });
    }));

    // Defence in depth: a panic inside Servo must not unwind across `extern
    // "C"`, which aborts the host. The panic hook has logged it; report it as
    // this evaluation's failure instead. The closure was dropped unrun.
    if evaluated.is_err() {
        let error = CString::new("internal Servo error while starting the evaluation").unwrap();
        callback(ptr::null(), error.as_ptr(), user_data);
    }
}
