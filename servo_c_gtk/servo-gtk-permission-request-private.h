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

/*
 * What a web view's default permission dialog remembers. The engine keeps an
 * answer only per page global, so a page that asks twice before the first
 * answer, or asks again after a reload, would get a second dialog. Here,
 * requests for the same permission and origin wait for the one dialog that
 * is open, and an Allow holds for the web view's lifetime. Block is not
 * remembered: the next request asks again.
 */
typedef struct _ServoGtkPermissionPrompts ServoGtkPermissionPrompts;

ServoGtkPermissionPrompts *servo_gtk_permission_prompts_new   (void);
/* The web view goes away: deny what waits, forget the grants, and drop the
 * web view's reference. An open dialog's answer then affects only its own
 * request. */
void                       servo_gtk_permission_prompts_close (ServoGtkPermissionPrompts *prompts);

/* TRUE if `request` needs a dialog; then answer it with
 * servo_gtk_permission_request_finish_prompt(). FALSE if it was allowed
 * already, or waits for the dialog that is open. */
gboolean servo_gtk_permission_request_begin_prompt  (ServoGtkPermissionRequest *request,
                                                     ServoGtkPermissionPrompts *prompts);
/* The dialog for `request` was answered: answer it, and the requests that
 * waited for it. */
void     servo_gtk_permission_request_finish_prompt (ServoGtkPermissionRequest *request,
                                                     gboolean                   allow);

G_END_DECLS

#endif /* SERVO_GTK_PERMISSION_REQUEST_PRIVATE_H */
