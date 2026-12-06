#include "servo-gtk-permission-request.h"
#include "servo-gtk-permission-request-private.h"

/*
 * Wraps the engine's ServoPermissionRequest. It is answered -- and with that
 * freed -- by allow/deny, or denied on finalize: an application that drops
 * the request without answering refuses the permission.
 */
struct _ServoGtkPermissionRequest {
    GObject                 parent_instance;
    ServoPermissionRequest *request; /* NULL once answered */
    ServoGtkPermission      permission;
    gchar                  *uri;
};

G_DEFINE_FINAL_TYPE(ServoGtkPermissionRequest, servo_gtk_permission_request, G_TYPE_OBJECT)

GType
servo_gtk_permission_get_type(void)
{
    static gsize type = 0;

    if (g_once_init_enter(&type)) {
        static const GEnumValue values[] = {
            { SERVO_GTK_PERMISSION_GEOLOCATION, "SERVO_GTK_PERMISSION_GEOLOCATION", "geolocation" },
            { SERVO_GTK_PERMISSION_NOTIFICATIONS, "SERVO_GTK_PERMISSION_NOTIFICATIONS", "notifications" },
            { SERVO_GTK_PERMISSION_PUSH, "SERVO_GTK_PERMISSION_PUSH", "push" },
            { SERVO_GTK_PERMISSION_MIDI, "SERVO_GTK_PERMISSION_MIDI", "midi" },
            { SERVO_GTK_PERMISSION_CAMERA, "SERVO_GTK_PERMISSION_CAMERA", "camera" },
            { SERVO_GTK_PERMISSION_MICROPHONE, "SERVO_GTK_PERMISSION_MICROPHONE", "microphone" },
            { SERVO_GTK_PERMISSION_SPEAKER, "SERVO_GTK_PERMISSION_SPEAKER", "speaker" },
            { SERVO_GTK_PERMISSION_DEVICE_INFO, "SERVO_GTK_PERMISSION_DEVICE_INFO", "device-info" },
            { SERVO_GTK_PERMISSION_BACKGROUND_SYNC, "SERVO_GTK_PERMISSION_BACKGROUND_SYNC", "background-sync" },
            { SERVO_GTK_PERMISSION_BLUETOOTH, "SERVO_GTK_PERMISSION_BLUETOOTH", "bluetooth" },
            { SERVO_GTK_PERMISSION_PERSISTENT_STORAGE, "SERVO_GTK_PERMISSION_PERSISTENT_STORAGE", "persistent-storage" },
            { SERVO_GTK_PERMISSION_SCREEN_WAKE_LOCK, "SERVO_GTK_PERMISSION_SCREEN_WAKE_LOCK", "screen-wake-lock" },
            { SERVO_GTK_PERMISSION_GAMEPAD, "SERVO_GTK_PERMISSION_GAMEPAD", "gamepad" },
            { 0, NULL, NULL }
        };

        g_once_init_leave(&type, g_enum_register_static("ServoGtkPermission", values));
    }

    return type;
}

static void
servo_gtk_permission_request_finalize(GObject *object)
{
    ServoGtkPermissionRequest *self = SERVO_GTK_PERMISSION_REQUEST(object);

    /* Fail closed: unanswered means refused. */
    servo_gtk_permission_request_deny(self);
    g_clear_pointer(&self->uri, g_free);

    G_OBJECT_CLASS(servo_gtk_permission_request_parent_class)->finalize(object);
}

static void
servo_gtk_permission_request_class_init(ServoGtkPermissionRequestClass *klass)
{
    G_OBJECT_CLASS(klass)->finalize = servo_gtk_permission_request_finalize;
}

static void
servo_gtk_permission_request_init(ServoGtkPermissionRequest *self)
{
    (void) self;
}

ServoGtkPermissionRequest *
servo_gtk_permission_request_new_for_engine(ServoPermissionRequest *request)
{
    ServoGtkPermissionRequest *self = g_object_new(SERVO_GTK_TYPE_PERMISSION_REQUEST, NULL);

    self->request = request;
    /* The FFI values are the public ones. */
    self->permission = (ServoGtkPermission) servo_permission_request_get_feature(request);
    self->uri = g_strdup(servo_permission_request_get_url(request));
    return self;
}

ServoGtkPermission
servo_gtk_permission_request_get_permission(ServoGtkPermissionRequest *request)
{
    g_return_val_if_fail(SERVO_GTK_IS_PERMISSION_REQUEST(request), SERVO_GTK_PERMISSION_GEOLOCATION);

    return request->permission;
}

const gchar *
servo_gtk_permission_request_get_uri(ServoGtkPermissionRequest *request)
{
    g_return_val_if_fail(SERVO_GTK_IS_PERMISSION_REQUEST(request), NULL);

    return request->uri;
}

gboolean
servo_gtk_permission_request_is_answered(ServoGtkPermissionRequest *request)
{
    g_return_val_if_fail(SERVO_GTK_IS_PERMISSION_REQUEST(request), TRUE);

    return request->request == NULL;
}

void
servo_gtk_permission_request_allow(ServoGtkPermissionRequest *request)
{
    g_return_if_fail(SERVO_GTK_IS_PERMISSION_REQUEST(request));

    if (request->request != NULL) {
        servo_permission_request_allow(request->request);
        request->request = NULL;
    }
}

void
servo_gtk_permission_request_deny(ServoGtkPermissionRequest *request)
{
    g_return_if_fail(SERVO_GTK_IS_PERMISSION_REQUEST(request));

    if (request->request != NULL) {
        servo_permission_request_deny(request->request);
        request->request = NULL;
    }
}
