/*
 * The microphone Servo's pages get: the system's default audio input,
 * captured with GStreamer and pushed into the engine
 * (servo_audio_input_push(), see servo/servo-media-backend.rs).
 *
 * Registered by servo_gtk_init() and withdrawn by the last
 * servo_gtk_release(). The capture pipeline only runs while a page reads the
 * microphone -- the engine says when -- and a page only gets to read it once
 * the user allowed it (ServoGtkWebView::permission-request). Built without
 * GStreamer, or with SERVO_GTK_MICROPHONE=0 in the environment, pages get no
 * microphone, as before; an application can then register its own provider.
 *
 * SERVO_GTK_MICROPHONE_SOURCE picks the source as a gst-launch description,
 * e.g. "pulsesrc device=alsa_input.usb-..." for one device, or
 * "audiotestsrc is-live=true" for a test tone; the default is autoaudiosrc,
 * the system's default input.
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

/* Main thread only. */
static gboolean    providing;
static GstElement *pipeline;
static guint       bus_watch_id;

static void servo_gtk_microphone_stop_capture(void);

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

static void
servo_gtk_microphone_start_capture(void)
{
    const gchar *source = g_getenv("SERVO_GTK_MICROPHONE_SOURCE");
    GError      *error = NULL;
    GstElement  *sink;
    GstBus      *bus;
    gchar       *description;

    if (pipeline != NULL) {
        return;
    }
    description = g_strdup_printf(
        "%s ! audioconvert ! audioresample ! "
        "audio/x-raw,format=" SERVO_GTK_MICROPHONE_FORMAT ",layout=interleaved,channels=1,"
        "rate=" G_STRINGIFY(SERVO_GTK_MICROPHONE_RATE) " ! "
        "appsink name=sink sync=false max-buffers=50 drop=true",
        source != NULL && *source != '\0' ? source : "autoaudiosrc");
    pipeline = gst_parse_launch(description, &error);
    g_free(description);
    if (pipeline == NULL) {
        g_warning("Servo: cannot capture from the microphone: %s",
                  error != NULL ? error->message : "unknown error");
        g_clear_error(&error);
        return;
    }
    g_clear_error(&error);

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
}

/* On the main thread: follow what the engine reported. */
static gboolean
servo_gtk_microphone_apply(gpointer data)
{
    if (providing) {
        if (GPOINTER_TO_INT(data)) {
            servo_gtk_microphone_start_capture();
        } else {
            servo_gtk_microphone_stop_capture();
        }
    }
    return G_SOURCE_REMOVE;
}

/* ServoAudioInputActiveCallback, on Servo's audio thread. */
static void
servo_gtk_microphone_on_active(bool active, void *user_data)
{
    (void) user_data;
    g_main_context_invoke(NULL, servo_gtk_microphone_apply, GINT_TO_POINTER(active ? 1 : 0));
}

void
servo_gtk_microphone_start_providing(void)
{
    GError            *error = NULL;
    GstElementFactory *source;
    GstElementFactory *sink;
    gboolean           usable;

    if (providing || g_strcmp0(g_getenv("SERVO_GTK_MICROPHONE"), "0") == 0) {
        return;
    }
    if (!gst_init_check(NULL, NULL, &error)) {
        g_warning("Servo: GStreamer is unusable, pages get no microphone: %s",
                  error != NULL ? error->message : "unknown error");
        g_clear_error(&error);
        return;
    }
    source = gst_element_factory_find("autoaudiosrc");
    sink = gst_element_factory_find("appsink");
    usable = (source != NULL || g_getenv("SERVO_GTK_MICROPHONE_SOURCE") != NULL) && sink != NULL;
    g_clear_object(&source);
    g_clear_object(&sink);
    if (!usable) {
        g_warning("Servo: GStreamer lacks autoaudiosrc or appsink, pages get no microphone.");
        return;
    }

    providing = TRUE;
    servo_audio_input_set_provider("Default microphone", servo_gtk_microphone_on_active, NULL);
}

void
servo_gtk_microphone_stop_providing(void)
{
    if (!providing) {
        return;
    }
    providing = FALSE;
    servo_audio_input_set_provider(NULL, NULL, NULL);
    servo_gtk_microphone_stop_capture();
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

#endif /* HAVE_GSTREAMER */
