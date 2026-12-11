#include <string.h>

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

/*
 * Answers the user asked to keep ("Don't ask again for this site"), for every
 * web view in the process: key "<permission nick> <scheme>://<host>:<port>"
 * in group DECISIONS_GROUP, TRUE for Allow and FALSE for Block. Saved to
 * `decisions_path` when servo_gtk_init() was given a data directory, kept in
 * memory only otherwise. Main thread only, like the dialogs that fill it.
 */
#define DECISIONS_GROUP "decisions"
#define DECISIONS_FILE  "permissions.ini"

static GKeyFile *servo_gtk_permission_decisions;
static gchar    *servo_gtk_permission_decisions_path;

static GKeyFile *
servo_gtk_permission_decisions_get(void)
{
    if (servo_gtk_permission_decisions == NULL) {
        servo_gtk_permission_decisions = g_key_file_new();
    }
    return servo_gtk_permission_decisions;
}

void
servo_gtk_permission_decisions_load(const gchar *data_dir)
{
    GError *error = NULL;

    g_return_if_fail(data_dir != NULL);

    g_free(servo_gtk_permission_decisions_path);
    servo_gtk_permission_decisions_path = g_build_filename(data_dir, DECISIONS_FILE, NULL);
    if (!g_key_file_load_from_file(servo_gtk_permission_decisions_get(),
                                   servo_gtk_permission_decisions_path, G_KEY_FILE_NONE, &error)) {
        if (!g_error_matches(error, G_FILE_ERROR, G_FILE_ERROR_NOENT)) {
            g_warning("Servo: cannot read %s: %s", servo_gtk_permission_decisions_path,
                      error->message);
        }
        g_clear_error(&error);
    }
}

/* Write the decisions out, readable by the user only. */
static void
servo_gtk_permission_decisions_save(void)
{
    GError *error = NULL;
    gchar  *dir;
    gchar  *data;
    gsize   length;

    if (servo_gtk_permission_decisions_path == NULL) {
        return;
    }
    dir = g_path_get_dirname(servo_gtk_permission_decisions_path);
    g_mkdir_with_parents(dir, 0700);
    g_free(dir);
    data = g_key_file_to_data(servo_gtk_permission_decisions_get(), &length, NULL);
    if (!g_file_set_contents_full(servo_gtk_permission_decisions_path, data, (gssize) length,
                                  G_FILE_SET_CONTENTS_CONSISTENT, 0600, &error)) {
        g_warning("Servo: cannot save %s: %s", servo_gtk_permission_decisions_path,
                  error->message);
        g_clear_error(&error);
    }
    g_free(data);
}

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
        servo_gtk_permission_request_finish_prompt(self, FALSE, FALSE);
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

/*
 * "<permission nick> <scheme>://<host>:<port>", the key of the decisions file
 * and the policies; "<permission nick> *" for every site when `uri` is NULL.
 * NULL when the URI has no host or the key could not be stored safely.
 */
static gchar *
servo_gtk_permission_decision_key(ServoGtkPermission permission, const gchar *uri)
{
    GEnumClass *klass = g_type_class_ref(SERVO_GTK_TYPE_PERMISSION);
    GEnumValue *value = g_enum_get_value(klass, (gint) permission);
    GUri       *parsed = NULL;
    gchar      *key = NULL;

    if (value == NULL) {
        /* Not a permission: no key. */
    } else if (uri == NULL) {
        key = g_strdup_printf("%s *", value->value_nick);
    } else if ((parsed = g_uri_parse(uri, G_URI_FLAGS_NONE, NULL)) != NULL &&
               g_uri_get_host(parsed) != NULL && *g_uri_get_host(parsed) != '\0') {
        key = g_strdup_printf("%s %s://%s:%d", value->value_nick, g_uri_get_scheme(parsed),
                              g_uri_get_host(parsed), g_uri_get_port(parsed));
        /* GKeyFile keys cannot hold these; such a site is simply not kept. */
        if (strpbrk(key, "=[]\n\r") != NULL) {
            g_clear_pointer(&key, g_free);
        }
    }
    g_clear_pointer(&parsed, g_uri_unref);
    g_type_class_unref(klass);
    return key;
}

static gchar *
servo_gtk_permission_request_decision_key(ServoGtkPermissionRequest *request)
{
    return request->uri != NULL
               ? servo_gtk_permission_decision_key(request->permission, request->uri)
               : NULL;
}

/*
 * What the application set with servo_gtk_permission_set_policy(): decision
 * key to ServoGtkPermissionPolicy (ALLOW or DENY; ASK is not stored). Not
 * saved. Main thread only.
 */
static GHashTable *servo_gtk_permission_policies;

GType
servo_gtk_permission_policy_get_type(void)
{
    static gsize type = 0;

    if (g_once_init_enter(&type)) {
        static const GEnumValue values[] = {
            { SERVO_GTK_PERMISSION_POLICY_ASK, "SERVO_GTK_PERMISSION_POLICY_ASK", "ask" },
            { SERVO_GTK_PERMISSION_POLICY_ALLOW, "SERVO_GTK_PERMISSION_POLICY_ALLOW", "allow" },
            { SERVO_GTK_PERMISSION_POLICY_DENY, "SERVO_GTK_PERMISSION_POLICY_DENY", "deny" },
            { 0, NULL, NULL }
        };

        g_once_init_leave(&type, g_enum_register_static("ServoGtkPermissionPolicy", values));
    }

    return type;
}

gboolean
servo_gtk_permission_set_policy(ServoGtkPermission       permission,
                                const gchar             *uri,
                                ServoGtkPermissionPolicy policy)
{
    gchar *key;

    g_return_val_if_fail(policy == SERVO_GTK_PERMISSION_POLICY_ASK ||
                             policy == SERVO_GTK_PERMISSION_POLICY_ALLOW ||
                             policy == SERVO_GTK_PERMISSION_POLICY_DENY,
                         FALSE);

    key = servo_gtk_permission_decision_key(permission, uri);
    if (key == NULL) {
        return FALSE;
    }
    if (policy == SERVO_GTK_PERMISSION_POLICY_ASK) {
        if (servo_gtk_permission_policies != NULL) {
            g_hash_table_remove(servo_gtk_permission_policies, key);
        }
        g_free(key);
        return TRUE;
    }
    if (servo_gtk_permission_policies == NULL) {
        servo_gtk_permission_policies = g_hash_table_new_full(g_str_hash, g_str_equal, g_free, NULL);
    }
    g_hash_table_insert(servo_gtk_permission_policies, key, GINT_TO_POINTER(policy));
    return TRUE;
}

static ServoGtkPermissionPolicy
servo_gtk_permission_policy_lookup(const gchar *key)
{
    if (key == NULL || servo_gtk_permission_policies == NULL) {
        return SERVO_GTK_PERMISSION_POLICY_ASK;
    }
    return (ServoGtkPermissionPolicy) GPOINTER_TO_INT(
        g_hash_table_lookup(servo_gtk_permission_policies, key));
}

ServoGtkPermissionPolicy
servo_gtk_permission_get_policy(ServoGtkPermission permission, const gchar *uri)
{
    gchar                   *key = servo_gtk_permission_decision_key(permission, uri);
    ServoGtkPermissionPolicy policy = servo_gtk_permission_policy_lookup(key);

    g_free(key);
    return policy;
}

/*
 * How `request` is answered without a dialog: the application's policy for
 * the site, else the user's "Don't ask again" for it, else the application's
 * policy for every site.
 */
static ServoGtkPermissionPolicy
servo_gtk_permission_request_preset(ServoGtkPermissionRequest *request)
{
    gchar                   *key = servo_gtk_permission_request_decision_key(request);
    ServoGtkPermissionPolicy policy = servo_gtk_permission_policy_lookup(key);

    if (policy == SERVO_GTK_PERMISSION_POLICY_ASK && key != NULL &&
        servo_gtk_permission_decisions != NULL &&
        g_key_file_has_key(servo_gtk_permission_decisions, DECISIONS_GROUP, key, NULL)) {
        policy = g_key_file_get_boolean(servo_gtk_permission_decisions, DECISIONS_GROUP, key, NULL)
                     ? SERVO_GTK_PERMISSION_POLICY_ALLOW
                     : SERVO_GTK_PERMISSION_POLICY_DENY;
    }
    g_free(key);
    if (policy == SERVO_GTK_PERMISSION_POLICY_ASK) {
        key = servo_gtk_permission_decision_key(request->permission, NULL);
        policy = servo_gtk_permission_policy_lookup(key);
        g_free(key);
    }
    return policy;
}

gboolean
servo_gtk_permission_request_answer_preset(ServoGtkPermissionRequest *request)
{
    g_return_val_if_fail(SERVO_GTK_IS_PERMISSION_REQUEST(request), TRUE);

    switch (servo_gtk_permission_request_preset(request)) {
    case SERVO_GTK_PERMISSION_POLICY_ALLOW:
        servo_gtk_permission_request_allow(request);
        return TRUE;
    case SERVO_GTK_PERMISSION_POLICY_DENY:
        servo_gtk_permission_request_deny(request);
        return TRUE;
    case SERVO_GTK_PERMISSION_POLICY_ASK:
    default:
        return FALSE;
    }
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
servo_gtk_permission_request_finish_prompt(ServoGtkPermissionRequest *request,
                                           gboolean                   allow,
                                           gboolean                   remember)
{
    ServoGtkPermissionPrompts *prompts;
    gchar                     *key;
    gpointer                   stolen_key = NULL;
    gpointer                   waiting = NULL;

    g_return_if_fail(SERVO_GTK_IS_PERMISSION_REQUEST(request));

    if (remember) {
        gchar *decision = servo_gtk_permission_request_decision_key(request);

        if (decision != NULL) {
            g_key_file_set_boolean(servo_gtk_permission_decisions_get(), DECISIONS_GROUP,
                                   decision, allow);
            servo_gtk_permission_decisions_save();
            g_free(decision);
        }
    }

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
