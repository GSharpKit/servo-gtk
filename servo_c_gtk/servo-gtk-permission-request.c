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
    /* Set while this request's default dialog is open. */
    ServoGtkPermissionPrompts *prompts;
};

struct _ServoGtkPermissionPrompts {
    /* Keys ("<permission> <origin>") with an open dialog, each to a
     * GPtrArray of the requests waiting for it. */
    GHashTable *pending;
    /* Keys the user allowed. */
    GHashTable *granted;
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

    /* Fail closed: unanswered means refused -- and so for the requests that
     * waited for its dialog. */
    if (self->prompts != NULL) {
        servo_gtk_permission_request_finish_prompt(self, FALSE);
    }
    servo_gtk_permission_request_deny(self);
    g_clear_pointer(&self->uri, g_free);

    G_OBJECT_CLASS(servo_gtk_permission_request_parent_class)->finalize(object);
}

/* Free a closed ServoGtkPermissionPrompts' tables (g_rc_box clear func). */
static void
servo_gtk_permission_prompts_clear(gpointer data)
{
    ServoGtkPermissionPrompts *prompts = data;

    g_clear_pointer(&prompts->pending, g_hash_table_unref);
    g_clear_pointer(&prompts->granted, g_hash_table_unref);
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

ServoGtkPermissionPrompts *
servo_gtk_permission_prompts_new(void)
{
    ServoGtkPermissionPrompts *prompts = g_rc_box_new0(ServoGtkPermissionPrompts);

    prompts->pending = g_hash_table_new_full(g_str_hash, g_str_equal, g_free,
                                             (GDestroyNotify) g_ptr_array_unref);
    prompts->granted = g_hash_table_new_full(g_str_hash, g_str_equal, g_free, NULL);
    return prompts;
}

void
servo_gtk_permission_prompts_close(ServoGtkPermissionPrompts *prompts)
{
    GHashTableIter iter;
    gpointer       waiting;

    if (prompts == NULL) {
        return;
    }
    g_hash_table_iter_init(&iter, prompts->pending);
    while (g_hash_table_iter_next(&iter, NULL, &waiting)) {
        g_ptr_array_foreach(waiting, (GFunc) (void (*)(void)) servo_gtk_permission_request_deny, NULL);
    }
    g_hash_table_remove_all(prompts->pending);
    g_hash_table_remove_all(prompts->granted);
    g_rc_box_release_full(prompts, servo_gtk_permission_prompts_clear);
}

/* "<permission> <scheme>://<host>[:<port>]", or NULL when the URI has no host
 * (such a request is neither merged nor remembered). */
static gchar *
servo_gtk_permission_request_prompt_key(ServoGtkPermissionRequest *request)
{
    GUri  *uri = request->uri != NULL ? g_uri_parse(request->uri, G_URI_FLAGS_NONE, NULL) : NULL;
    gchar *key = NULL;

    if (uri != NULL && g_uri_get_host(uri) != NULL && *g_uri_get_host(uri) != '\0') {
        key = g_strdup_printf("%d %s://%s:%d", (int) request->permission, g_uri_get_scheme(uri),
                              g_uri_get_host(uri), g_uri_get_port(uri));
    }
    g_clear_pointer(&uri, g_uri_unref);
    return key;
}

gboolean
servo_gtk_permission_request_begin_prompt(ServoGtkPermissionRequest *request,
                                          ServoGtkPermissionPrompts *prompts)
{
    gchar     *key;
    GPtrArray *waiting;

    g_return_val_if_fail(SERVO_GTK_IS_PERMISSION_REQUEST(request), FALSE);
    g_return_val_if_fail(prompts != NULL, FALSE);
    g_return_val_if_fail(request->prompts == NULL, TRUE);

    key = servo_gtk_permission_request_prompt_key(request);
    if (key == NULL) {
        return TRUE;
    }
    if (g_hash_table_contains(prompts->granted, key)) {
        g_free(key);
        servo_gtk_permission_request_allow(request);
        return FALSE;
    }
    waiting = g_hash_table_lookup(prompts->pending, key);
    if (waiting != NULL) {
        g_free(key);
        g_ptr_array_add(waiting, g_object_ref(request));
        return FALSE;
    }
    g_hash_table_insert(prompts->pending, key, g_ptr_array_new_with_free_func(g_object_unref));
    request->prompts = g_rc_box_acquire(prompts);
    return TRUE;
}

void
servo_gtk_permission_request_finish_prompt(ServoGtkPermissionRequest *request, gboolean allow)
{
    ServoGtkPermissionPrompts *prompts;
    gchar                     *key;
    gpointer                   stolen_key = NULL;
    gpointer                   waiting = NULL;

    g_return_if_fail(SERVO_GTK_IS_PERMISSION_REQUEST(request));

    prompts = g_steal_pointer(&request->prompts);
    key = prompts != NULL && prompts->pending != NULL
              ? servo_gtk_permission_request_prompt_key(request)
              : NULL;
    if (key != NULL && g_hash_table_steal_extended(prompts->pending, key, &stolen_key, &waiting)) {
        if (allow) {
            g_hash_table_add(prompts->granted, g_steal_pointer(&stolen_key));
        }
    }
    g_free(stolen_key);
    g_free(key);
    if (prompts != NULL) {
        g_rc_box_release_full(prompts, servo_gtk_permission_prompts_clear);
    }

    if (allow) {
        servo_gtk_permission_request_allow(request);
    } else {
        servo_gtk_permission_request_deny(request);
    }
    if (waiting != NULL) {
        g_ptr_array_foreach(waiting,
                            (GFunc) (void (*)(void)) (allow ? servo_gtk_permission_request_allow
                                                            : servo_gtk_permission_request_deny),
                            NULL);
        g_ptr_array_unref(waiting);
    }
}
