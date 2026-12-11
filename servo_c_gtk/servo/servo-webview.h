/*
 * C ABI for libservoshell — a thin wrapper around Servo's WebView.
 *
 * All functions must be called from a single thread (the GTK main thread):
 * the underlying Servo objects are not thread-safe.
 *
 * Typical use from a GtkDrawingArea (CPU rendering, needs no GL at all):
 *   1. servo_webview_new()
 *   2. servo_webview_set_frame_ready_callback() -> copy RGBA into a texture
 *   3. drive servo_webview_spin() from a GtkWidget tick callback
 *   4. forward input via servo_webview_pointer_* / servo_webview_scroll
 *   5. servo_webview_free() on dispose
 *
 * Or from a GtkGLArea (GPU rendering in the area's own context):
 *   1. servo_webview_new_gl() once the area is realized; on NULL fall back
 *      to the GtkDrawingArea path above
 *   2. servo_webview_set_gl_frame_ready_callback() -> gtk_gl_area_queue_render()
 *   3. servo_webview_gl_blit() from the area's "render" handler
 *   4. as above
 *   5. servo_webview_free() before the area is unrealized
 */
#ifndef SERVO_WEBVIEW_H
#define SERVO_WEBVIEW_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Opaque handle to a single Servo webview. */
typedef struct ServoWebViewHandle ServoWebViewHandle;

/*
 * Invoked once per rendered frame with a tightly-packed RGBA8 buffer
 * (stride == width * 4). The pointer is valid only for the duration of the
 * call — copy the pixels before returning.
 */
typedef void (*ServoFrameReadyCallback)(const uint8_t *rgba,
                                        uint32_t       width,
                                        uint32_t       height,
                                        void          *user_data);

/*
 * Invoked when the page requests a different cursor. `name` is a
 * NUL-terminated CSS cursor name (e.g. "pointer"), valid only for the call.
 */
typedef void (*ServoCursorChangedCallback)(const char *name,
                                           void       *user_data);

/*
 * Invoked when the webview navigates to a new URL (link, redirect, history
 * traversal, or an embedder-issued load). `url` is a NUL-terminated UTF-8
 * string valid only for the duration of the call — copy it before returning.
 */
typedef void (*ServoUrlChangedCallback)(const char *url,
                                        void       *user_data);

/*
 * Keep Servo running while no webview exists, until the matching
 * servo_webview_release_engine(). Without a hold, the last servo_webview_free()
 * shuts Servo down, and since it cannot be started twice in one process every
 * later servo_webview_new*() returns NULL. Take one for as long as the
 * application runs and release it when the application quits -- Servo then
 * shuts down there, or at the last servo_webview_free() if handles remain.
 * A Servo still running when the process exits crashes it, so do release it.
 *
 * Holds are counted. Returns false, taking none, once Servo has shut down.
 */
bool servo_webview_hold_engine(void);
void servo_webview_release_engine(void);

/*
 * Persist cookies in `path`/cookie_jar.json: read when Servo starts (the first
 * servo_webview_new*()), written when it shuts down (the last
 * servo_webview_free() or servo_webview_release_engine()). NULL, the default, keeps cookies in memory only.
 *
 * Servo uses the same directory for hsts_list.json, localstorage.json and
 * auth_cache.json -- the latter holds HTTP authentication credentials in
 * plain text, so pick a directory only the user can read.
 * The HTTP cache is kept there as well, in http_cache.sqlite3 (at most
 * 100 MB), written at shutdown.
 *
 * `path` is UTF-8 and is created if missing. Call before the first webview is
 * created; returns false afterwards, or if the directory cannot be created.
 */
bool servo_webview_set_data_directory(const char *path);

/*
 * Create a webview with an initial surface of width x height device pixels.
 * `initial_uri` is the URL to load on creation, or NULL to start on
 * about:blank. Prefer supplying the initial URL here over a separate
 * servo_webview_load_uri() call immediately after creation: Servo creates the
 * browsing context together with this URL, whereas a separate load has to wait
 * for that context and loads about:blank first. Returns NULL on failure; free
 * with servo_webview_free().
 */
ServoWebViewHandle *servo_webview_new(uint32_t    width,
                                      uint32_t    height,
                                      const char *initial_uri);

/*
 * Makes the host's GL context current on the calling thread; returns whether
 * it succeeded (false: no context, issue no GL).
 */
typedef bool (*ServoGlMakeCurrentCallback)(void *user_data);

/*
 * Invoked once per painted frame on a servo_webview_new_gl() handle. The frame
 * is in the handle's offscreen framebuffer; schedule a redraw and copy it out
 * with servo_webview_gl_blit().
 */
typedef void (*ServoGlFrameReadyCallback)(void *user_data);

/*
 * Like servo_webview_new(), but Servo renders on the GPU inside a GL context
 * the host owns, e.g. a GtkGLArea's. That context must exist, `make_current`
 * must make it current (gtk_gl_area_make_current() and no gtk_gl_area_get_error()),
 * and it must outlive the handle: Servo calls `make_current` from this thread
 * during this call, while painting and during servo_webview_free(). The RGBA
 * frame callback is never invoked for such a handle.
 *
 * Returns NULL if the context is unusable (older than GL 3.2 / GLES 3.0, not
 * owned by EGL/GLX/WGL/CGL, ...) or Servo has been shut down; fall back to
 * servo_webview_new() in the first case.
 */
ServoWebViewHandle *servo_webview_new_gl(uint32_t                   width,
                                         uint32_t                   height,
                                         const char                *initial_uri,
                                         ServoGlMakeCurrentCallback make_current,
                                         void                      *user_data);

/* Destroy a handle. NULL is a no-op. */
void servo_webview_free(ServoWebViewHandle *webview);

/* Register/clear callbacks (pass NULL to clear). */
void servo_webview_set_frame_ready_callback(ServoWebViewHandle     *webview,
                                            ServoFrameReadyCallback callback,
                                            void                   *user_data);
void servo_webview_set_gl_frame_ready_callback(ServoWebViewHandle       *webview,
                                               ServoGlFrameReadyCallback callback,
                                               void                     *user_data);

/*
 * Copy the last painted frame of a servo_webview_new_gl() handle into the
 * framebuffer currently bound for drawing, scaled to width x height device
 * pixels. Call from the GtkGLArea "render" handler. Returns false (drawing
 * nothing) for a CPU handle.
 */
bool servo_webview_gl_blit(ServoWebViewHandle *webview,
                           uint32_t            width,
                           uint32_t            height);

/*
 * Fill the framebuffer currently bound for drawing with the white background.
 * Call from the GtkGLArea "render" handler while there is no handle to blit
 * yet; otherwise the area shows its uninitialised, black, buffer. Returns
 * false (drawing nothing) if GL could not be resolved for the current context.
 */
bool servo_webview_gl_clear(void);

void servo_webview_set_cursor_changed_callback(ServoWebViewHandle        *webview,
                                               ServoCursorChangedCallback callback,
                                               void                      *user_data);
void servo_webview_set_url_changed_callback(ServoWebViewHandle     *webview,
                                            ServoUrlChangedCallback callback,
                                            void                   *user_data);

/*
 * Load status values passed to ServoLoadStatusChangedCallback. Part of the
 * ABI; keep in sync with `servo_load_status` in servo-webview.rs.
 */
enum {
    SERVO_LOAD_STATUS_STARTED     = 0, /* navigation began, headers not parsed */
    SERVO_LOAD_STATUS_HEAD_PARSED = 1, /* <head> parsed, <body> exists */
    SERVO_LOAD_STATUS_COMPLETE    = 2, /* document and subresources loaded */
    SERVO_LOAD_STATUS_STOPPED     = 3  /* load stopped (window.stop(), embedder) */
};

/*
 * Invoked when the page's load status changes. Same-document navigations
 * (fragments, history.pushState) report nothing.
 */
typedef void (*ServoLoadStatusChangedCallback)(uint32_t status, void *user_data);

void servo_webview_set_load_status_changed_callback(ServoWebViewHandle            *webview,
                                                    ServoLoadStatusChangedCallback callback,
                                                    void                          *user_data);

/*
 * Asked before the page navigates: link, location assignment or form
 * submission. Return true to allow, false to cancel. `url` is valid only for
 * the call. Navigations started through this API (load_uri, reload, history),
 * HTTP redirects and an <iframe> loading its src are not asked about. Runs inside
 * servo_webview_spin(); must not free the handle.
 */
typedef bool (*ServoNavigationRequestCallback)(const char *url, void *user_data);

void servo_webview_set_navigation_request_callback(ServoWebViewHandle            *webview,
                                                   ServoNavigationRequestCallback callback,
                                                   void                          *user_data);

/*
 * Context menu. On a right click the page builds the menu itself -- entries,
 * which are enabled (Copy only with a selection), what was under the pointer
 * -- and hands it over as an opaque ServoContextMenu. The host owns it until
 * it calls exactly one of servo_context_menu_select() or
 * servo_context_menu_dismiss(); that may happen later, from the main loop.
 * Choosing an entry runs it inside Servo (Copy reaches the system clipboard).
 */
typedef struct ServoContextMenu ServoContextMenu;

/* What was under the pointer; servo_context_menu_get_flags(). */
enum {
    SERVO_CONTEXT_MENU_LINK          = 1 << 0,
    SERVO_CONTEXT_MENU_IMAGE         = 1 << 1,
    SERVO_CONTEXT_MENU_EDITABLE_TEXT = 1 << 2,
    SERVO_CONTEXT_MENU_SELECTION     = 1 << 3
};

/* Item actions; servo_context_menu_item_action(). Part of the ABI. */
enum {
    SERVO_CONTEXT_MENU_ACTION_GO_BACK                   = 0,
    SERVO_CONTEXT_MENU_ACTION_GO_FORWARD                = 1,
    SERVO_CONTEXT_MENU_ACTION_RELOAD                    = 2,
    SERVO_CONTEXT_MENU_ACTION_COPY_LINK                 = 3,
    SERVO_CONTEXT_MENU_ACTION_OPEN_LINK_IN_NEW_WEB_VIEW = 4,
    SERVO_CONTEXT_MENU_ACTION_COPY_IMAGE_LINK           = 5,
    SERVO_CONTEXT_MENU_ACTION_OPEN_IMAGE_IN_NEW_VIEW    = 6,
    SERVO_CONTEXT_MENU_ACTION_CUT                       = 7,
    SERVO_CONTEXT_MENU_ACTION_COPY                      = 8,
    SERVO_CONTEXT_MENU_ACTION_PASTE                     = 9,
    SERVO_CONTEXT_MENU_ACTION_SELECT_ALL                = 10
};
#define SERVO_CONTEXT_MENU_SEPARATOR UINT32_MAX

/*
 * Show `menu`. x, y, width, height (device pixels) are the area of the
 * clicked element, not the pointer position.
 */
typedef void (*ServoContextMenuCallback)(ServoContextMenu *menu,
                                         int32_t           x,
                                         int32_t           y,
                                         int32_t           width,
                                         int32_t           height,
                                         void             *user_data);

/* Servo withdrew the last menu (e.g. the page navigated): close it. It must
 * still be finished; doing so then has no effect. */
typedef void (*ServoContextMenuHiddenCallback)(void *user_data);

/* `hide` may be NULL. With no `show` callback menus are dismissed unseen. */
void servo_webview_set_context_menu_callback(ServoWebViewHandle            *webview,
                                             ServoContextMenuCallback       show,
                                             ServoContextMenuHiddenCallback hide,
                                             void                          *user_data);

/* SERVO_CONTEXT_MENU_* flags for what was under the pointer. */
uint32_t servo_context_menu_get_flags(const ServoContextMenu *menu);
/* The link / image under the pointer, or NULL; valid until the menu is finished. */
const char *servo_context_menu_get_link_url(const ServoContextMenu *menu);
const char *servo_context_menu_get_image_url(const ServoContextMenu *menu);

/* Items, separators included. The action is SERVO_CONTEXT_MENU_SEPARATOR for
 * a separator; the label (Servo's English text, e.g. "Copy") is then NULL and
 * otherwise valid until the menu is finished. */
size_t      servo_context_menu_get_n_items(const ServoContextMenu *menu);
uint32_t    servo_context_menu_item_action(const ServoContextMenu *menu, size_t index);
const char *servo_context_menu_item_label(const ServoContextMenu *menu, size_t index);
bool        servo_context_menu_item_enabled(const ServoContextMenu *menu, size_t index);

/* Finish the menu: run `action` (an unknown one dismisses), or choose nothing.
 * Either frees `menu`. */
void servo_context_menu_select(ServoContextMenu *menu, uint32_t action);
void servo_context_menu_dismiss(ServoContextMenu *menu);

/*
 * File picker. Activating an <input type="file"> (a click, or the page's own
 * input.click()) asks for files, handed over as an opaque ServoFilePicker. The
 * host owns it until it calls exactly one of servo_file_picker_submit() or
 * servo_file_picker_dismiss(); that may happen later, from the main loop. The
 * chosen files show up in the input's `files`, so the page can upload them.
 */
typedef struct ServoFilePicker ServoFilePicker;

typedef void (*ServoFilePickerCallback)(ServoFilePicker *picker, void *user_data);

/* With no callback pickers are dismissed unseen: file inputs get no files. */
void servo_webview_set_file_picker_callback(ServoWebViewHandle     *webview,
                                            ServoFilePickerCallback callback,
                                            void                   *user_data);

/* Whether the page allows several files (<input multiple>). */
bool servo_file_picker_get_select_multiple(const ServoFilePicker *picker);
/* Whether the page wants a folder (<input webkitdirectory>): submit that one
 * folder's path, and Servo hands the page every file below it. */
bool servo_file_picker_get_select_directory(const ServoFilePicker *picker);
/* File extensions from the input's `accept`, without the dot ("mp3"); none
 * means any file. Valid until the picker is finished; NULL out of range. */
size_t      servo_file_picker_get_n_filters(const ServoFilePicker *picker);
const char *servo_file_picker_get_filter(const ServoFilePicker *picker, size_t index);

/* Finish the picker: hand over `n_paths` file names in the platform's file
 * name encoding (as g_file_get_path() returns them; NULL entries are skipped,
 * none left dismisses), or choose nothing. Either frees `picker`. */
void servo_file_picker_submit(ServoFilePicker    *picker,
                              const char *const  *paths,
                              size_t              n_paths);
void servo_file_picker_dismiss(ServoFilePicker *picker);

/*
 * Tooltips. `text` (UTF-8, valid only for the call) is the tooltip to show at
 * the pointer; NULL withdraws it: the `title` of the element under the
 * pointer (or its nearest ancestor with one), else an image's `alt` text.
 * With no callback tooltips are not shown.
 */
typedef void (*ServoTooltipCallback)(const char *text, void *user_data);

void servo_webview_set_tooltip_callback(ServoWebViewHandle  *webview,
                                        ServoTooltipCallback callback,
                                        void                *user_data);

/*
 * Page title. `title` (UTF-8, valid only for the call) is the new title of
 * the page, or NULL when it has none.
 */
typedef void (*ServoTitleChangedCallback)(const char *title, void *user_data);

void servo_webview_set_title_changed_callback(ServoWebViewHandle       *webview,
                                              ServoTitleChangedCallback callback,
                                              void                     *user_data);

/*
 * Favicon. `pixels` is `width` x `height` RGBA, 8 bits per channel, not
 * premultiplied, rows `width * 4` bytes apart, valid only for the call. NULL
 * (with a size of 0) means the page has no favicon, e.g. while a new page
 * loads.
 */
typedef void (*ServoFaviconChangedCallback)(const uint8_t *pixels,
                                            uint32_t       width,
                                            uint32_t       height,
                                            void          *user_data);

void servo_webview_set_favicon_changed_callback(ServoWebViewHandle         *webview,
                                                ServoFaviconChangedCallback callback,
                                                void                       *user_data);

/*
 * Permission prompts. A page feature that needs consent -- the microphone or
 * camera for getUserMedia(), geolocation, notifications -- asks through an
 * opaque ServoPermissionRequest. The host owns it until it calls exactly one
 * of servo_permission_request_allow() or servo_permission_request_deny();
 * that may happen later, after a dialog. Servo remembers the answer for the
 * page until it is reloaded. Without a callback every request is denied.
 */
typedef struct ServoPermissionRequest ServoPermissionRequest;

/* Features; servo_permission_request_get_feature(). Part of the ABI. */
enum {
    SERVO_PERMISSION_GEOLOCATION        = 0,
    SERVO_PERMISSION_NOTIFICATIONS      = 1,
    SERVO_PERMISSION_PUSH               = 2,
    SERVO_PERMISSION_MIDI               = 3,
    SERVO_PERMISSION_CAMERA             = 4,
    SERVO_PERMISSION_MICROPHONE         = 5,
    SERVO_PERMISSION_SPEAKER            = 6,
    SERVO_PERMISSION_DEVICE_INFO        = 7,
    SERVO_PERMISSION_BACKGROUND_SYNC    = 8,
    SERVO_PERMISSION_BLUETOOTH          = 9,
    SERVO_PERMISSION_PERSISTENT_STORAGE = 10,
    SERVO_PERMISSION_SCREEN_WAKE_LOCK   = 11,
    SERVO_PERMISSION_GAMEPAD            = 12
};

typedef void (*ServoPermissionRequestCallback)(ServoPermissionRequest *request,
                                               void                   *user_data);

void servo_webview_set_permission_request_callback(ServoWebViewHandle            *webview,
                                                   ServoPermissionRequestCallback callback,
                                                   void                          *user_data);

/* Microphone indicator: `active` is true while the page holds a live
 * getUserMedia audio track, false once it stopped them all, navigated away or
 * was closed. Called from servo_webview_spin(). */
typedef void (*ServoMicrophoneCallback)(bool active, void *user_data);

void servo_webview_set_microphone_callback(ServoWebViewHandle     *webview,
                                           ServoMicrophoneCallback callback,
                                           void                   *user_data);

/* The SERVO_PERMISSION_* feature asked for. */
uint32_t    servo_permission_request_get_feature(const ServoPermissionRequest *request);
/* The asking page's URL (UTF-8), or NULL; valid until answered. Show the
 * user its origin: that is who gets the permission. */
const char *servo_permission_request_get_url(const ServoPermissionRequest *request);

/* Answer the request. Either frees it. */
void servo_permission_request_allow(ServoPermissionRequest *request);
void servo_permission_request_deny(ServoPermissionRequest *request);

/*
 * Microphone. Process-wide, like Servo itself: one input shared by every web
 * view. Without a provider pages get no microphone. With one,
 * getUserMedia({audio: true}) gives them an audio track carrying what the
 * host pushes, and enumerateDevices() lists one audio input named `label`.
 *
 * Servo grants getUserMedia without asking anybody, so a host that registers
 * a provider answers for consent: capture only what the user agreed to, and
 * show that the microphone is in use.
 */

/* `active` is true when a page starts reading the microphone and false when
 * the last one stops: start and stop capturing accordingly. Called on Servo's
 * audio thread, not the main thread. */
typedef void (*ServoAudioInputActiveCallback)(bool active, void *user_data);

/* Become the microphone (`label` UTF-8, NULL for "Microphone"), or stop being
 * it with a NULL `callback`. If a page is already reading, `callback` is told
 * right away. */
void servo_audio_input_set_provider(const char                   *label,
                                    ServoAudioInputActiveCallback callback,
                                    void                         *user_data);

/* The host's audio inputs: what pages see in enumerateDevices() and ask for
 * with getUserMedia({audio: {deviceId}}). `id` is stable and opaque;
 * `group_id` (opaque, NULL for none) is shared by the inputs of one physical
 * device (MediaDeviceInfo.groupId). */
typedef struct {
    const char *id;
    const char *label;
    bool        is_default;
    const char *group_id;
} ServoAudioInputDevice;

/* Replace the list (copied; pages get a devicechange event if it changed).
 * With none, pages see one generic input. */
void servo_audio_input_set_devices(const ServoAudioInputDevice *devices, size_t n);

/* Pages want another input: the id the most recently started reading track
 * asked for, or NULL for the default. Capture from it. Servo's audio thread
 * (or the main thread); before the matching active callback. */
typedef void (*ServoAudioInputDeviceCallback)(const char *device_id, void *user_data);

void servo_audio_input_set_device_callback(ServoAudioInputDeviceCallback callback,
                                           void                         *user_data);

/*
 * Decoder for pages' AudioContext.decodeAudioData(), process-wide. Without
 * one, decoding fails. The callback runs on an engine worker thread with the
 * whole file in `data`; decode before returning: report the channel count
 * (servo_audio_decode_ready), then interleaved float frames at `sample_rate`
 * (servo_audio_decode_push), or a failure (servo_audio_decode_fail). `job`
 * is only valid during the call.
 */
typedef struct ServoAudioDecode ServoAudioDecode;

typedef void (*ServoAudioDecoderCallback)(const uint8_t    *data,
                                          size_t            len,
                                          uint32_t          sample_rate,
                                          ServoAudioDecode *job,
                                          void             *user_data);

void servo_audio_set_decoder(ServoAudioDecoderCallback callback, void *user_data);
void servo_audio_decode_ready(ServoAudioDecode *job, uint32_t channels);
void servo_audio_decode_push(ServoAudioDecode *job, const float *samples, size_t frames);
void servo_audio_decode_fail(ServoAudioDecode *job, const char *message);

/* Hand captured audio to the pages reading it: `n_frames` frames of
 * `channels` interleaved floats (-1.0 to 1.0) at `sample_rate` Hz, mixed down
 * to mono and resampled per AudioContext. Dropped while nobody reads. Any
 * thread; push small chunks (10-20 ms) as they arrive. */
void servo_audio_input_push(const float *samples,
                            size_t       n_frames,
                            uint32_t     channels,
                            uint32_t     sample_rate);

/* The current SERVO_LOAD_STATUS_* value; COMPLETE for a NULL handle. */
uint32_t servo_webview_get_load_status(ServoWebViewHandle *webview);

/*
 * Console log levels passed to ServoConsoleMessageCallback. Part of the ABI;
 * keep in sync with the `servo_console` module in servo-webview.rs.
 */
typedef enum {
    SERVO_CONSOLE_LOG   = 0,
    SERVO_CONSOLE_DEBUG = 1,
    SERVO_CONSOLE_INFO  = 2,
    SERVO_CONSOLE_WARN  = 3,
    SERVO_CONSOLE_ERROR = 4,
    SERVO_CONSOLE_TRACE = 5,
    SERVO_CONSOLE_DIR   = 6,
    SERVO_CONSOLE_TABLE = 7
} ServoConsoleLevel;

/*
 * Invoked for every console.* message logged by the page. `message` is a
 * NUL-terminated UTF-8 string valid only for the duration of the call.
 * Indispensable when debugging a page that renders blank: without it, script
 * errors and warnings are discarded.
 */
typedef void (*ServoConsoleMessageCallback)(uint32_t    level,
                                            const char *message,
                                            void       *user_data);

void servo_webview_set_console_message_callback(ServoWebViewHandle         *webview,
                                                ServoConsoleMessageCallback callback,
                                                void                       *user_data);

/* Navigation. */

/*
 * Load `uri`. Requested before the top-level browsing context exists, the load
 * is held back and issued once it does; only the latest such request is kept.
 */
void servo_webview_load_uri(ServoWebViewHandle *webview, const char *uri);
void servo_webview_reload(ServoWebViewHandle *webview);
void servo_webview_go_back(ServoWebViewHandle *webview);
void servo_webview_go_forward(ServoWebViewHandle *webview);

/*
 * Session history changed: whether servo_webview_go_back() and
 * servo_webview_go_forward() have an entry to go to.
 */
typedef void (*ServoHistoryChangedCallback)(bool  can_go_back,
                                            bool  can_go_forward,
                                            void *user_data);

void servo_webview_set_history_changed_callback(ServoWebViewHandle         *webview,
                                                ServoHistoryChangedCallback callback,
                                                void                       *user_data);

/* Surface size in device pixels. */
void servo_webview_resize(ServoWebViewHandle *webview,
                          uint32_t            width,
                          uint32_t            height);

/* Input. `button`: 1 = left, 2 = middle, 3 = right (GDK numbering). */
void servo_webview_pointer_move(ServoWebViewHandle *webview, double x, double y);
void servo_webview_pointer_button(ServoWebViewHandle *webview,
                                  uint32_t            button,
                                  bool                pressed,
                                  double              x,
                                  double              y);
/*
 * Scroll by (dx, dy) at surface position (x, y). Servo scrolls the scrollable
 * area under that point, so it must be the pointer's real position: a fixed
 * point scrolls whatever sits there instead of what the user is pointing at.
 *
 * servo_webview_scroll() takes wheel units of 20 pixels each;
 * servo_webview_scroll_pixels() takes pixels, in the same space as (x, y), so
 * a toolkit can apply its own scroll step.
 */
void servo_webview_scroll(ServoWebViewHandle *webview,
                          double              dx,
                          double              dy,
                          double              x,
                          double              y);
void servo_webview_scroll_pixels(ServoWebViewHandle *webview,
                                 double              dx,
                                 double              dy,
                                 double              x,
                                 double              y);

/*
 * Named keys understood by servo_webview_key(). SERVO_KEY_CHARACTER means the
 * key produced text — pass its Unicode codepoint in the `unicode` argument. All
 * other values identify a non-printable key and ignore `unicode`. These values
 * are part of the ABI; keep them in sync with the `servo_key` module in
 * servo-webview.rs.
 */
typedef enum {
    SERVO_KEY_CHARACTER = 0,
    SERVO_KEY_UNIDENTIFIED = 1,
    SERVO_KEY_ENTER = 2,
    SERVO_KEY_TAB = 3,
    SERVO_KEY_BACKSPACE = 4,
    SERVO_KEY_DELETE = 5,
    SERVO_KEY_ESCAPE = 6,
    SERVO_KEY_ARROW_LEFT = 7,
    SERVO_KEY_ARROW_RIGHT = 8,
    SERVO_KEY_ARROW_UP = 9,
    SERVO_KEY_ARROW_DOWN = 10,
    SERVO_KEY_HOME = 11,
    SERVO_KEY_END = 12,
    SERVO_KEY_PAGE_UP = 13,
    SERVO_KEY_PAGE_DOWN = 14
} ServoKey;

/* Modifier bitmask for servo_webview_key(). */
typedef enum {
    SERVO_MODIFIER_NONE    = 0,
    SERVO_MODIFIER_SHIFT   = 1 << 0,
    SERVO_MODIFIER_CONTROL = 1 << 1,
    SERVO_MODIFIER_ALT     = 1 << 2,
    SERVO_MODIFIER_META    = 1 << 3
} ServoModifier;

/*
 * Report a key press (`pressed`) or release. `key` is a ServoKey; when it is
 * SERVO_KEY_CHARACTER, `unicode` carries the typed character's Unicode
 * codepoint (0 otherwise). `modifiers` is a bitmask of ServoModifier flags.
 */
void servo_webview_key(ServoWebViewHandle *webview,
                       uint32_t            key,
                       uint32_t            unicode,
                       uint32_t            modifiers,
                       bool                pressed);

/*
 * Pump Servo's event loop once. Call regularly from a GTK tick/timeout source;
 * the frame-ready callback fires synchronously from inside this call.
 */
void servo_webview_spin(ServoWebViewHandle *webview);

/*
 * Current URL as a newly-allocated UTF-8 string, or NULL. Free with
 * servo_string_free().
 */
char *servo_webview_get_uri(ServoWebViewHandle *webview);

/* Free a string returned by this library. NULL is a no-op. */
void servo_string_free(char *string);


typedef void (*ServoScriptResultCallback)(const char *result_json,
                                          const char *error,
                                          void       *user_data);

void servo_webview_evaluate_script(ServoWebViewHandle        *webview,
                                   const char                *script,
                                   ServoScriptResultCallback  callback,
                                   void                      *user_data);

#ifdef __cplusplus
}
#endif

#endif /* SERVO_WEBVIEW_H */
