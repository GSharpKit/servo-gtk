#ifndef SERVO_GTK_MICROPHONE_PRIVATE_H
#define SERVO_GTK_MICROPHONE_PRIVATE_H

/* Internal to the servogtk libraries; not installed, not introspected. */

#include <glib.h>

G_BEGIN_DECLS

/* Make the system's default audio input the engine's microphone (see
 * servo-gtk-microphone.c). Main thread. No-ops without GStreamer. */
void servo_gtk_microphone_start_providing (void);
void servo_gtk_microphone_stop_providing (void);

/* Public, declared in servo-gtk3-view.h / servo-gtk4-view.h; repeated so the
 * shared implementation is checked against them. */
gchar **servo_gtk_get_microphones (void);
gchar  *servo_gtk_get_microphone_label (const gchar *id);
void    servo_gtk_set_microphone (const gchar *id, gboolean exclusive);

G_END_DECLS

#endif /* SERVO_GTK_MICROPHONE_PRIVATE_H */
