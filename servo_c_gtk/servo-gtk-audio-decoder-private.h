#ifndef SERVO_GTK_AUDIO_DECODER_PRIVATE_H
#define SERVO_GTK_AUDIO_DECODER_PRIVATE_H

/* Internal to the servogtk libraries; not installed, not introspected. */

#include <glib.h>

G_BEGIN_DECLS

/* Decode pages' decodeAudioData() with GStreamer (see
 * servo-gtk-audio-decoder.c). Main thread. No-ops without GStreamer. */
void servo_gtk_audio_decoder_start (void);
void servo_gtk_audio_decoder_stop (void);

G_END_DECLS

#endif /* SERVO_GTK_AUDIO_DECODER_PRIVATE_H */
