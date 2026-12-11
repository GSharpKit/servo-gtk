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

/**
 * ServoGtkPermissionPolicy:
 * @SERVO_GTK_PERMISSION_POLICY_ASK: ask the user, as without a policy
 * @SERVO_GTK_PERMISSION_POLICY_ALLOW: grant without asking
 * @SERVO_GTK_PERMISSION_POLICY_DENY: refuse without asking
 *
 * How the default permission dialog answers, see
 * servo_gtk_permission_set_policy().
 */
typedef enum {
    SERVO_GTK_PERMISSION_POLICY_ASK   = 0,
    SERVO_GTK_PERMISSION_POLICY_ALLOW = 1,
    SERVO_GTK_PERMISSION_POLICY_DENY  = 2
} ServoGtkPermissionPolicy;

#define SERVO_GTK_TYPE_PERMISSION_POLICY (servo_gtk_permission_policy_get_type ())
GType servo_gtk_permission_policy_get_type (void) G_GNUC_CONST;

/**
 * servo_gtk_permission_set_policy:
 * @permission: the permission
 * @uri: (nullable): a page of the site, e.g. `https://example.com/`, for that
 *   site's scheme, host and port; or %NULL for every site
 * @policy: how to answer, or %SERVO_GTK_PERMISSION_POLICY_ASK to drop the
 *   policy set before for @permission and @uri
 *
 * Answers requests for @permission without the default dialog, e.g.
 * `servo_gtk_permission_set_policy (SERVO_GTK_PERMISSION_MICROPHONE,
 * "https://example.com/", SERVO_GTK_PERMISSION_POLICY_ALLOW)` lets that site
 * record without a question. It applies to every web view in the process,
 * from the next request on, and is not saved: set it again after a restart.
 *
 * It is the default answer: a #ServoGtkWebView::permission-request handler
 * that answers a request still comes first. A policy for the site wins over
 * what the user asked the dialog to keep ("Don't ask again for this site"),
 * which wins over a policy for every site.
 *
 * Call it from the main thread.
 *
 * Returns: %TRUE; %FALSE if @uri has no host
 */
gboolean servo_gtk_permission_set_policy (ServoGtkPermission       permission,
                                          const gchar             *uri,
                                          ServoGtkPermissionPolicy policy);

/**
 * servo_gtk_permission_get_policy:
 * @permission: the permission
 * @uri: (nullable): a page of the site, or %NULL for every site
 *
 * Returns: the policy servo_gtk_permission_set_policy() set for exactly
 *   @permission and @uri; %SERVO_GTK_PERMISSION_POLICY_ASK if none
 */
ServoGtkPermissionPolicy servo_gtk_permission_get_policy (ServoGtkPermission permission,
                                                          const gchar       *uri);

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
