/*
 * The decoder behind a page's AudioContext.decodeAudioData() -- an uploaded
 * recording, a sound effect: GStreamer, in whatever formats its installed
 * plugins read (servo_audio_set_decoder(), see servo/servo-media-backend.rs).
 *
 * Registered by servo_gtk_init() and withdrawn by the last
 * servo_gtk_release(). The engine calls it on a worker thread of its own and
 * waits for it, so each file is decoded synchronously here. The data stays in
 * memory (a seekable GMemoryInputStream, so demuxers that need to seek, such
 * as MP4's, work): it may be a patient's recording, and is never written to
 * disk. Without GStreamer, decodeAudioData() fails at once.
 */
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#include <glib.h>

#include "servo-gtk-audio-decoder-private.h"
#include "servo-webview.h"

#ifdef HAVE_GSTREAMER
#include <gio/gio.h>
#include <gst/app/gstappsink.h>
#include <gst/gst.h>

#if G_BYTE_ORDER == G_LITTLE_ENDIAN
#define SERVO_GTK_DECODER_FORMAT "F32LE"
#else
#define SERVO_GTK_DECODER_FORMAT "F32BE"
#endif

/* A decode that makes no progress for this long has hung. */
#define SERVO_GTK_DECODER_STALL_US (10 * G_TIME_SPAN_SECOND)

static gboolean decoding;

/* Report the bus's first error, if any. */
static gboolean
servo_gtk_audio_decoder_failed(GstBus *bus, ServoAudioDecode *job)
{
    GstMessage *message = gst_bus_pop_filtered(bus, GST_MESSAGE_ERROR);
    GError     *error = NULL;

    if (message == NULL) {
        return FALSE;
    }
    gst_message_parse_error(message, &error, NULL);
    servo_audio_decode_fail(job, error != NULL ? error->message : "decoding failed");
    g_clear_error(&error);
    gst_message_unref(message);
    return TRUE;
}

/* ServoAudioDecoderCallback, on the engine's decoder thread. */
static void
servo_gtk_audio_decoder_decode(const uint8_t    *data,
                               size_t            len,
                               uint32_t          sample_rate,
                               ServoAudioDecode *job,
                               void             *user_data)
{
    GError       *error = NULL;
    GstElement   *pipeline;
    GstElement   *source;
    GstElement   *sink;
    GInputStream *stream;
    GstBus       *bus;
    gchar        *description;
    gboolean      ready = FALSE;
    gint64        progress = g_get_monotonic_time();

    (void) user_data;

    description = g_strdup_printf(
        "giostreamsrc name=src ! decodebin ! audioconvert ! audioresample ! "
        "audio/x-raw,format=" SERVO_GTK_DECODER_FORMAT ",layout=interleaved,rate=%u ! "
        "appsink name=sink sync=false",
        sample_rate);
    pipeline = gst_parse_launch(description, &error);
    g_free(description);
    if (pipeline == NULL) {
        servo_audio_decode_fail(job, error != NULL ? error->message : "no decoder pipeline");
        g_clear_error(&error);
        return;
    }
    g_clear_error(&error);

    /* The bytes are only valid during this call, which outlives the pipeline. */
    stream = g_memory_input_stream_new_from_data(data, (gssize) len, NULL);
    source = gst_bin_get_by_name(GST_BIN(pipeline), "src");
    g_object_set(source, "stream", stream, NULL);
    gst_object_unref(source);
    g_object_unref(stream);

    sink = gst_bin_get_by_name(GST_BIN(pipeline), "sink");
    bus = gst_element_get_bus(pipeline);

    if (gst_element_set_state(pipeline, GST_STATE_PLAYING) == GST_STATE_CHANGE_FAILURE) {
        if (!servo_gtk_audio_decoder_failed(bus, job)) {
            servo_audio_decode_fail(job, "the audio could not be decoded");
        }
        goto done;
    }

    for (;;) {
        GstSample *sample = gst_app_sink_try_pull_sample(GST_APP_SINK(sink), 100 * GST_MSECOND);

        if (sample != NULL) {
            GstBuffer *buffer = gst_sample_get_buffer(sample);
            GstMapInfo map;

            if (!ready) {
                GstStructure *caps = gst_caps_get_structure(gst_sample_get_caps(sample), 0);
                gint          channels = 0;

                if (!gst_structure_get_int(caps, "channels", &channels) || channels <= 0) {
                    gst_sample_unref(sample);
                    servo_audio_decode_fail(job, "decoded audio without channels");
                    goto done;
                }
                servo_audio_decode_ready(job, (uint32_t) channels);
                ready = TRUE;
            }
            if (buffer != NULL && gst_buffer_map(buffer, &map, GST_MAP_READ)) {
                GstStructure *caps = gst_caps_get_structure(gst_sample_get_caps(sample), 0);
                gint          channels = 1;

                gst_structure_get_int(caps, "channels", &channels);
                servo_audio_decode_push(job, (const float *) map.data,
                                        map.size / sizeof(float) / (gsize) MAX(channels, 1));
                gst_buffer_unmap(buffer, &map);
            }
            gst_sample_unref(sample);
            progress = g_get_monotonic_time();
            continue;
        }
        if (gst_app_sink_is_eos(GST_APP_SINK(sink))) {
            /* Not one sample: nothing in there was audio. */
            if (!ready) {
                servo_audio_decode_fail(job, "no audio found");
            }
            break;
        }
        if (servo_gtk_audio_decoder_failed(bus, job)) {
            break;
        }
        if (g_get_monotonic_time() - progress > SERVO_GTK_DECODER_STALL_US) {
            servo_audio_decode_fail(job, "decoding stalled");
            break;
        }
    }

done:
    gst_element_set_state(pipeline, GST_STATE_NULL);
    gst_object_unref(bus);
    gst_object_unref(sink);
    gst_object_unref(pipeline);
}

void
servo_gtk_audio_decoder_start(void)
{
    GError *error = NULL;

    if (decoding) {
        return;
    }
    if (!gst_init_check(NULL, NULL, &error)) {
        g_warning("Servo: GStreamer is unusable, pages cannot decode audio: %s",
                  error != NULL ? error->message : "unknown error");
        g_clear_error(&error);
        return;
    }
    decoding = TRUE;
    servo_audio_set_decoder(servo_gtk_audio_decoder_decode, NULL);
}

void
servo_gtk_audio_decoder_stop(void)
{
    if (!decoding) {
        return;
    }
    decoding = FALSE;
    servo_audio_set_decoder(NULL, NULL);
}

#else /* !HAVE_GSTREAMER */

void
servo_gtk_audio_decoder_start(void)
{
}

void
servo_gtk_audio_decoder_stop(void)
{
}

#endif /* HAVE_GSTREAMER */
