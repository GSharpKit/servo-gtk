#ifndef SERVO_GTK_PERMISSION_REQUEST_PRIVATE_H
#define SERVO_GTK_PERMISSION_REQUEST_PRIVATE_H

/* Internal to the servogtk libraries; not installed, not introspected. */

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#include "servo-gtk-permission-request.h"
#include "servo-webview.h"

G_BEGIN_DECLS

/* Takes ownership of `request`: it is answered through the new object. */
ServoGtkPermissionRequest *servo_gtk_permission_request_new_for_engine (ServoPermissionRequest *request);

G_END_DECLS

#endif /* SERVO_GTK_PERMISSION_REQUEST_PRIVATE_H */
