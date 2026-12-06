#ifndef SERVO_GTK_PERMISSION_REQUEST_H
#define SERVO_GTK_PERMISSION_REQUEST_H

#include <glib-object.h>

G_BEGIN_DECLS

/**
 * ServoGtkPermission:
 * @SERVO_GTK_PERMISSION_GEOLOCATION: the position, for `navigator.geolocation`
 * @SERVO_GTK_PERMISSION_NOTIFICATIONS: desktop notifications
 * @SERVO_GTK_PERMISSION_PUSH: push messages
 * @SERVO_GTK_PERMISSION_MIDI: MIDI devices
 * @SERVO_GTK_PERMISSION_CAMERA: the camera, for `getUserMedia({video})`
 * @SERVO_GTK_PERMISSION_MICROPHONE: the microphone, for `getUserMedia({audio})`
 * @SERVO_GTK_PERMISSION_SPEAKER: audio output selection
 * @SERVO_GTK_PERMISSION_DEVICE_INFO: device information
 * @SERVO_GTK_PERMISSION_BACKGROUND_SYNC: background synchronization
 * @SERVO_GTK_PERMISSION_BLUETOOTH: Bluetooth devices
 * @SERVO_GTK_PERMISSION_PERSISTENT_STORAGE: storage that is not evicted
 * @SERVO_GTK_PERMISSION_SCREEN_WAKE_LOCK: keeping the screen on
 * @SERVO_GTK_PERMISSION_GAMEPAD: gamepads
 *
 * What a #ServoGtkPermissionRequest asks for.
 */
typedef enum {
    SERVO_GTK_PERMISSION_GEOLOCATION        = 0,
    SERVO_GTK_PERMISSION_NOTIFICATIONS      = 1,
    SERVO_GTK_PERMISSION_PUSH               = 2,
    SERVO_GTK_PERMISSION_MIDI               = 3,
    SERVO_GTK_PERMISSION_CAMERA             = 4,
    SERVO_GTK_PERMISSION_MICROPHONE         = 5,
    SERVO_GTK_PERMISSION_SPEAKER            = 6,
    SERVO_GTK_PERMISSION_DEVICE_INFO        = 7,
    SERVO_GTK_PERMISSION_BACKGROUND_SYNC    = 8,
    SERVO_GTK_PERMISSION_BLUETOOTH          = 9,
    SERVO_GTK_PERMISSION_PERSISTENT_STORAGE = 10,
    SERVO_GTK_PERMISSION_SCREEN_WAKE_LOCK   = 11,
    SERVO_GTK_PERMISSION_GAMEPAD            = 12
} ServoGtkPermission;

#define SERVO_GTK_TYPE_PERMISSION (servo_gtk_permission_get_type ())
GType servo_gtk_permission_get_type (void) G_GNUC_CONST;

#define SERVO_GTK_TYPE_PERMISSION_REQUEST (servo_gtk_permission_request_get_type ())

/**
 * ServoGtkPermissionRequest:
 *
 * A page asking for a permission, see #ServoGtkWebView::permission-request.
 *
 * Answer it exactly once with servo_gtk_permission_request_allow() or
 * servo_gtk_permission_request_deny(); later answers are ignored. A request
 * that is finalized unanswered is denied, so dropping it fails closed. The
 * engine remembers the answer for the page until it is reloaded --
 * `navigator.permissions.query()` reports it -- remembering it longer is up
 * to the application.
 */
G_DECLARE_FINAL_TYPE (ServoGtkPermissionRequest, servo_gtk_permission_request,
                      SERVO_GTK, PERMISSION_REQUEST, GObject)

/**
 * servo_gtk_permission_request_get_permission:
 * @request: a #ServoGtkPermissionRequest
 *
 * Returns: what the page asks for
 */
ServoGtkPermission servo_gtk_permission_request_get_permission (ServoGtkPermissionRequest *request);

/**
 * servo_gtk_permission_request_get_uri:
 * @request: a #ServoGtkPermissionRequest
 *
 * The page asking. Show its origin to the user: that is who gets the
 * permission.
 *
 * Returns: (nullable): the URI of the page asking, or %NULL if unknown
 */
const gchar *servo_gtk_permission_request_get_uri (ServoGtkPermissionRequest *request);

/**
 * servo_gtk_permission_request_is_answered:
 * @request: a #ServoGtkPermissionRequest
 *
 * Returns: %TRUE once the request has been allowed or denied
 */
gboolean servo_gtk_permission_request_is_answered (ServoGtkPermissionRequest *request);

/**
 * servo_gtk_permission_request_allow:
 * @request: a #ServoGtkPermissionRequest
 *
 * Grants the permission. Does nothing if the request was already answered.
 */
void servo_gtk_permission_request_allow (ServoGtkPermissionRequest *request);

/**
 * servo_gtk_permission_request_deny:
 * @request: a #ServoGtkPermissionRequest
 *
 * Refuses the permission. Does nothing if the request was already answered.
 */
void servo_gtk_permission_request_deny (ServoGtkPermissionRequest *request);

G_END_DECLS

#endif /* SERVO_GTK_PERMISSION_REQUEST_H */
