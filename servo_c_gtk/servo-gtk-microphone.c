/*
 * The microphone Servo's pages get: the system's audio inputs, captured with
 * GStreamer and pushed into the engine (servo_audio_input_push(), see
 * servo/servo-media-backend.rs).
 *
 * Registered by servo_gtk_init() and withdrawn by the last
 * servo_gtk_release(). The capture pipeline only runs while a page reads the
 * microphone -- the engine says when -- and a page only gets to read it once
 * the user allowed it (ServoGtkWebView::permission-request). Built without
 * GStreamer, or with SERVO_GTK_MICROPHONE=0 in the environment, pages get no
 * microphone, as before; an application can then register its own provider.
 *
 * Devices: a GstDeviceMonitor lists the inputs and follows them coming and
 * going. Pages see them through enumerateDevices() with a stable, opaque id
 * (a hash of the system's name for the device) and pick one with
 * getUserMedia({audio: {deviceId}}). The application can set a default, or
 * restrict pages to one input (servo_gtk_set_microphone()).
 *
 * SERVO_GTK_MICROPHONE_SOURCE overrides the source as a gst-launch
 * description, e.g. "audiotestsrc is-live=true" for a test tone.
 */
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#include <glib.h>

#include "servo-gtk-microphone-private.h"
#include "servo-webview.h"

#ifdef HAVE_GSTREAMER
#include <gst/app/gstappsink.h>
#include <gst/gst.h>

/* What is captured: mono 32-bit float, at a rate every context resamples
 * from. The engine resamples per AudioContext. */
#define SERVO_GTK_MICROPHONE_RATE 48000

#if G_BYTE_ORDER == G_LITTLE_ENDIAN
#define SERVO_GTK_MICROPHONE_FORMAT "F32LE"
#else
#define SERVO_GTK_MICROPHONE_FORMAT "F32BE"
#endif

/* One of the system's inputs. */
typedef struct {
    gchar     *id;
    gchar     *label;
    gboolean   is_default;
    GstDevice *device;
} ServoGtkMicrophone;

/* Main thread only. */
static gboolean          providing;
static GstElement       *pipeline;
static guint             bus_watch_id;
static GstDeviceMonitor *monitor;
static guint             monitor_watch_id;
static GPtrArray        *microphones;      /* of ServoGtkMicrophone */
static gchar            *app_device;       /* servo_gtk_set_microphone() */
static gboolean          app_exclusive;
static gchar            *page_device;      /* what pages asked for */
static gchar            *capture_device;   /* what the pipeline captures */
static gboolean          page_reading;

static void servo_gtk_microphone_stop_capture(void);
static void servo_gtk_microphone_start_capture(void);

static void
servo_gtk_microphone_free(gpointer data)
{
    ServoGtkMicrophone *microphone = data;

    g_free(microphone->id);
    g_free(microphone->label);
    gst_clear_object(&microphone->device);
    g_free(microphone);
}

/*
 * A stable, opaque id: the same device gets the same id across runs, and it
 * tells pages nothing about the system. Hashed from the most stable name the
 * platform gives (PipeWire / PulseAudio node name, WASAPI id, Core Audio
 * unique id), falling back to the display name.
 */
static gchar *
servo_gtk_microphone_id(GstDevice *device)
{
    static const char *const keys[] = { "node.name", "device.strid", "unique-id", "object.path", NULL };
    GstStructure *properties = gst_device_get_properties(device);
    gchar        *key = NULL;
    gchar        *hash;
    gchar        *id;

    for (const char *const *name = keys; properties != NULL && *name != NULL && key == NULL; name++) {
        const gchar *value = gst_structure_get_string(properties, *name);

        if (value != NULL && *value != '\0') {
            key = g_strdup(value);
        }
    }
    if (properties != NULL) {
        gst_structure_free(properties);
    }
    if (key == NULL) {
        key = gst_device_get_display_name(device);
    }
    hash = g_compute_checksum_for_string(G_CHECKSUM_SHA256, key != NULL ? key : "", -1);
    id = g_strndup(hash, 32);
    g_free(hash);
    g_free(key);
    return id;
}

static ServoGtkMicrophone *
servo_gtk_microphone_find(const gchar *id)
{
    for (guint i = 0; id != NULL && microphones != NULL && i < microphones->len; i++) {
        ServoGtkMicrophone *microphone = g_ptr_array_index(microphones, i);

        if (g_strcmp0(microphone->id, id) == 0) {
            return microphone;
        }
    }
    return NULL;
}

/* The input to capture now: the application's when it is exclusive, else
 * the one pages asked for, else the application's default, else the
 * system's (NULL). Inputs that are gone count as not asked for. */
static const gchar *
servo_gtk_microphone_effective(void)
{
    if (app_exclusive) {
        return servo_gtk_microphone_find(app_device) != NULL ? app_device : NULL;
    }
    if (servo_gtk_microphone_find(page_device) != NULL) {
        return page_device;
    }
    return servo_gtk_microphone_find(app_device) != NULL ? app_device : NULL;
}

/* Tell the engine which inputs pages may see. */
static void
servo_gtk_microphone_publish(void)
{
    GArray *list;

    if (!providing || microphones == NULL) {
        return;
    }
    list = g_array_new(FALSE, TRUE, sizeof(ServoAudioInputDevice));
    for (guint i = 0; i < microphones->len; i++) {
        ServoGtkMicrophone   *microphone = g_ptr_array_index(microphones, i);
        ServoAudioInputDevice entry;

        if (app_exclusive && app_device != NULL && g_strcmp0(microphone->id, app_device) != 0) {
            continue;
        }
        entry.id = microphone->id;
        entry.label = microphone->label;
        /* Exclusive: the one input is the default too. */
        entry.is_default = app_exclusive ? TRUE : microphone->is_default;
        g_array_append_val(list, entry);
    }
    servo_audio_input_set_devices((const ServoAudioInputDevice *) (void *) list->data, list->len);
    g_array_free(list, TRUE);
}

/* Capture from the input that should be captured, restarting if needed. */
static void
servo_gtk_microphone_follow(void)
{
    const gchar *effective = servo_gtk_microphone_effective();

    if (!page_reading) {
        return;
    }
    if (pipeline != NULL && g_strcmp0(effective, capture_device) == 0) {
        return;
    }
    servo_gtk_microphone_stop_capture();
    servo_gtk_microphone_start_capture();
}

/* Rebuild the device list from the monitor. */
static void
servo_gtk_microphone_refresh(void)
{
    GList *devices;

    if (monitor == NULL) {
        return;
    }
    g_clear_pointer(&microphones, g_ptr_array_unref);
    microphones = g_ptr_array_new_with_free_func(servo_gtk_microphone_free);
    devices = gst_device_monitor_get_devices(monitor);
    for (GList *l = devices; l != NULL; l = l->next) {
        GstDevice          *device = l->data;
        GstStructure       *properties = gst_device_get_properties(device);
        ServoGtkMicrophone *microphone = g_new0(ServoGtkMicrophone, 1);

        microphone->id = servo_gtk_microphone_id(device);
        microphone->label = gst_device_get_display_name(device);
        if (properties != NULL) {
            gst_structure_get_boolean(properties, "is-default", &microphone->is_default);
            gst_structure_free(properties);
        }
        microphone->device = gst_object_ref(device);
        /* Two nodes of one device may hash alike; keep the first. */
        if (servo_gtk_microphone_find(microphone->id) != NULL) {
            servo_gtk_microphone_free(microphone);
            continue;
        }
        g_ptr_array_add(microphones, microphone);
    }
    g_list_free_full(devices, gst_object_unref);
    servo_gtk_microphone_publish();
    /* An unplugged input falls back to the next choice. */
    servo_gtk_microphone_follow();
}

static gboolean
servo_gtk_microphone_on_monitor_message(GstBus *bus, GstMessage *message, gpointer user_data)
{
    (void) bus;
    (void) user_data;
    switch (GST_MESSAGE_TYPE(message)) {
    case GST_MESSAGE_DEVICE_ADDED:
    case GST_MESSAGE_DEVICE_REMOVED:
    case GST_MESSAGE_DEVICE_CHANGED:
        servo_gtk_microphone_refresh();
        break;
    default:
        break;
    }
    return G_SOURCE_CONTINUE;
}

/* GStreamer is usable, and the device monitor runs. */
static gboolean
servo_gtk_microphone_ensure_monitor(void)
{
    GError *error = NULL;
    GstBus *bus;

    if (monitor != NULL) {
        return TRUE;
    }
    if (!gst_init_check(NULL, NULL, &error)) {
        g_warning("Servo: GStreamer is unusable, pages get no microphone: %s",
                  error != NULL ? error->message : "unknown error");
        g_clear_error(&error);
        return FALSE;
    }
    monitor = gst_device_monitor_new();
    gst_device_monitor_add_filter(monitor, "Audio/Source", NULL);
    bus = gst_device_monitor_get_bus(monitor);
    monitor_watch_id = gst_bus_add_watch(bus, servo_gtk_microphone_on_monitor_message, NULL);
    gst_object_unref(bus);
    /* Without a device provider there is still the default source. */
    if (!gst_device_monitor_start(monitor)) {
        g_debug("Servo: no audio device monitor; only the default input is offered.");
    }
    servo_gtk_microphone_refresh();
    return TRUE;
}

/* appsink, on GStreamer's streaming thread: hand the samples to Servo. */
static GstFlowReturn
servo_gtk_microphone_on_sample(GstAppSink *sink, gpointer user_data)
{
    GstSample *sample = gst_app_sink_pull_sample(sink);
    GstBuffer *buffer;
    GstMapInfo map;

    (void) user_data;
    if (sample == NULL) {
        return GST_FLOW_EOS;
    }
    buffer = gst_sample_get_buffer(sample);
    if (buffer != NULL && gst_buffer_map(buffer, &map, GST_MAP_READ)) {
        servo_audio_input_push((const float *) map.data, map.size / sizeof(float), 1,
                               SERVO_GTK_MICROPHONE_RATE);
        gst_buffer_unmap(buffer, &map);
    }
    gst_sample_unref(sample);
    return GST_FLOW_OK;
}

static gboolean
servo_gtk_microphone_on_bus_message(GstBus *bus, GstMessage *message, gpointer user_data)
{
    (void) bus;
    (void) user_data;
    if (GST_MESSAGE_TYPE(message) == GST_MESSAGE_ERROR) {
        GError *error = NULL;

        gst_message_parse_error(message, &error, NULL);
        g_warning("Servo: the microphone failed: %s", error != NULL ? error->message : "unknown error");
        g_clear_error(&error);
        /* Pages keep their track, but it carries silence. */
        bus_watch_id = 0;
        servo_gtk_microphone_stop_capture();
        return G_SOURCE_REMOVE;
    }
    return G_SOURCE_CONTINUE;
}

/* The source element: the override, the chosen device, or the default. */
static GstElement *
servo_gtk_microphone_make_source(const gchar *device_id, GError **error)
{
    const gchar        *override = g_getenv("SERVO_GTK_MICROPHONE_SOURCE");
    ServoGtkMicrophone *microphone = servo_gtk_microphone_find(device_id);

    if (override != NULL && *override != '\0') {
        return gst_parse_bin_from_description(override, TRUE, error);
    }
    if (microphone != NULL) {
        GstElement *source = gst_device_create_element(microphone->device, NULL);

        if (source != NULL) {
            return source;
        }
    }
    return gst_element_factory_make("autoaudiosrc", NULL);
}

static void
servo_gtk_microphone_start_capture(void)
{
    const gchar *device_id = servo_gtk_microphone_effective();
    GError      *error = NULL;
    GstElement  *source;
    GstElement  *convert;
    GstElement  *sink;
    GstBus      *bus;

    if (pipeline != NULL) {
        return;
    }
    source = servo_gtk_microphone_make_source(device_id, &error);
    convert = gst_parse_bin_from_description(
        "audioconvert ! audioresample ! "
        "audio/x-raw,format=" SERVO_GTK_MICROPHONE_FORMAT ",layout=interleaved,channels=1,"
        "rate=" G_STRINGIFY(SERVO_GTK_MICROPHONE_RATE) " ! "
        "appsink name=sink sync=false max-buffers=50 drop=true",
        TRUE, error == NULL ? &error : NULL);
    if (source == NULL || convert == NULL) {
        g_warning("Servo: cannot capture from the microphone: %s",
                  error != NULL ? error->message : "no source element");
        g_clear_error(&error);
        gst_clear_object(&source);
        gst_clear_object(&convert);
        return;
    }
    g_clear_error(&error);

    pipeline = gst_pipeline_new("servo-microphone");
    gst_bin_add_many(GST_BIN(pipeline), source, convert, NULL);
    if (!gst_element_link(source, convert)) {
        g_warning("Servo: the microphone source cannot be linked.");
        gst_clear_object(&pipeline);
        return;
    }

    sink = gst_bin_get_by_name(GST_BIN(pipeline), "sink");
    {
        GstAppSinkCallbacks callbacks = { 0 };

        callbacks.new_sample = servo_gtk_microphone_on_sample;
        gst_app_sink_set_callbacks(GST_APP_SINK(sink), &callbacks, NULL, NULL);
    }
    gst_object_unref(sink);

    bus = gst_element_get_bus(pipeline);
    bus_watch_id = gst_bus_add_watch(bus, servo_gtk_microphone_on_bus_message, NULL);
    gst_object_unref(bus);

    g_free(capture_device);
    capture_device = g_strdup(device_id);
    g_debug("Servo: capturing from %s",
            servo_gtk_microphone_find(device_id) != NULL
                ? servo_gtk_microphone_find(device_id)->label : "the default input");

    if (gst_element_set_state(pipeline, GST_STATE_PLAYING) == GST_STATE_CHANGE_FAILURE) {
        g_warning("Servo: the microphone could not be started.");
        servo_gtk_microphone_stop_capture();
    }
}

static void
servo_gtk_microphone_stop_capture(void)
{
    if (bus_watch_id != 0) {
        g_source_remove(bus_watch_id);
        bus_watch_id = 0;
    }
    if (pipeline != NULL) {
        gst_element_set_state(pipeline, GST_STATE_NULL);
        gst_clear_object(&pipeline);
    }
    g_clear_pointer(&capture_device, g_free);
}

/* On the main thread: follow what the engine reported. */
static gboolean
servo_gtk_microphone_apply_active(gpointer data)
{
    if (providing) {
        page_reading = GPOINTER_TO_INT(data);
        if (page_reading) {
            servo_gtk_microphone_follow();
        } else {
            servo_gtk_microphone_stop_capture();
        }
    }
    return G_SOURCE_REMOVE;
}

static gboolean
servo_gtk_microphone_apply_device(gpointer data)
{
    g_free(page_device);
    page_device = data;
    if (providing) {
        servo_gtk_microphone_follow();
    }
    return G_SOURCE_REMOVE;
}

/* ServoAudioInputActiveCallback, on Servo's audio thread. */
static void
servo_gtk_microphone_on_active(bool active, void *user_data)
{
    (void) user_data;
    g_main_context_invoke(NULL, servo_gtk_microphone_apply_active, GINT_TO_POINTER(active ? 1 : 0));
}

/* ServoAudioInputDeviceCallback, on Servo's audio (or main) thread. */
static void
servo_gtk_microphone_on_device(const char *device_id, void *user_data)
{
    (void) user_data;
    g_main_context_invoke(NULL, servo_gtk_microphone_apply_device, g_strdup(device_id));
}

void
servo_gtk_microphone_start_providing(void)
{
    if (providing || g_strcmp0(g_getenv("SERVO_GTK_MICROPHONE"), "0") == 0) {
        return;
    }
    if (!servo_gtk_microphone_ensure_monitor()) {
        return;
    }
    providing = TRUE;
    servo_audio_input_set_provider("Default microphone", servo_gtk_microphone_on_active, NULL);
    servo_audio_input_set_device_callback(servo_gtk_microphone_on_device, NULL);
    servo_gtk_microphone_publish();
}

void
servo_gtk_microphone_stop_providing(void)
{
    if (!providing) {
        return;
    }
    providing = FALSE;
    page_reading = FALSE;
    servo_audio_input_set_device_callback(NULL, NULL);
    servo_audio_input_set_provider(NULL, NULL, NULL);
    servo_audio_input_set_devices(NULL, 0);
    servo_gtk_microphone_stop_capture();
}

gchar **
servo_gtk_get_microphones(void)
{
    GPtrArray *ids = g_ptr_array_new();

    if (servo_gtk_microphone_ensure_monitor()) {
        /* The default first, as pages see them. */
        for (int pass = 0; pass < 2; pass++) {
            for (guint i = 0; i < microphones->len; i++) {
                ServoGtkMicrophone *microphone = g_ptr_array_index(microphones, i);

                if (microphone->is_default == (pass == 0)) {
                    g_ptr_array_add(ids, g_strdup(microphone->id));
                }
            }
        }
    }
    g_ptr_array_add(ids, NULL);
    return (gchar **) g_ptr_array_free(ids, FALSE);
}

gchar *
servo_gtk_get_microphone_label(const gchar *id)
{
    ServoGtkMicrophone *microphone;

    if (!servo_gtk_microphone_ensure_monitor()) {
        return NULL;
    }
    microphone = servo_gtk_microphone_find(id);
    return microphone != NULL ? g_strdup(microphone->label) : NULL;
}

void
servo_gtk_set_microphone(const gchar *id, gboolean exclusive)
{
    g_free(app_device);
    app_device = g_strdup(id);
    app_exclusive = id != NULL && exclusive;
    servo_gtk_microphone_publish();
    servo_gtk_microphone_follow();
}

#else /* !HAVE_GSTREAMER */

void
servo_gtk_microphone_start_providing(void)
{
}

void
servo_gtk_microphone_stop_providing(void)
{
}

gchar **
servo_gtk_get_microphones(void)
{
    return g_new0(gchar *, 1);
}

gchar *
servo_gtk_get_microphone_label(const gchar *id)
{
    (void) id;
    return NULL;
}

void
servo_gtk_set_microphone(const gchar *id, gboolean exclusive)
{
    (void) id;
    (void) exclusive;
}

#endif /* HAVE_GSTREAMER */
