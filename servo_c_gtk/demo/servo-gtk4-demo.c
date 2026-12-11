//
// Created by mkj on 23.06.2026.
//
#include <gtk/gtk.h>
#include <glib/gstdio.h>
#ifndef G_OS_WIN32
#include <unistd.h>
#endif

#include "servo-gtk4-view.h"
#include "servo-gtk-pdf-server.h"


/*
 * Where to look for a PDF.js release when $PDFJS_DIR is not set. Each entry is
 * a directory containing build/ and web/.
 */
static const gchar *const PDFJS_SEARCH_PATH[] = {
    "/usr/share/pdf.js",
    "/usr/share/javascript/pdf",
    "/usr/share/pdfjs",
    NULL
};

/*
 * Per-window state, shared by every tab in it. Owned by the window.
 *
 * The PDF server is started on first use and kept for the life of the window:
 * restarting it would change the origin, throwing away Servo's cache of the
 * viewer. It is per window rather than per tab for the same reason.
 */
typedef struct {
    GtkWidget            *window;
    GtkWidget            *notebook;
    ServoGtkPdfServer    *server;
    /* Numbers tabs in the log, so a create can be matched to its free. */
    guint                 next_tab_id;
} DemoWindow;

/*
 * Per-tab state. Owned by the tab's web view (g_object_set_data_full), so it
 * lives exactly as long as the web view does -- including past the tab being
 * closed, while one of the widget's asynchronous calls (script result, print
 * result) still holds a reference to the view. The widget pointers are weak:
 * they belong to the page and may be gone before the web view is.
 */
typedef struct {
    DemoWindow           *win;
    ServoGtkWebView      *web_view;
    guint                 id;
    GtkWidget            *page;
    GtkWidget            *tab_icon;
    GtkWidget            *tab_label;
    GtkWidget            *url_entry;
    GtkWidget            *print_button;
    /* Path of the PDF currently shown, so it can be spooled to a printer. */
    gchar                *current_pdf;
} DemoTab;

/*
 * Web views alive in this process. Every one owns a Servo webview, painter,
 * WebRender instance and swgl framebuffer, so this is the number to watch
 * when testing that closing a tab really frees its engine.
 */
static guint live_web_views = 0;

static void
demo_window_free(gpointer data)
{
    DemoWindow *win = data;

    g_clear_object(&win->server);
    g_free(win);
}

static void
demo_window_error(DemoWindow *win, const gchar *format, ...) G_GNUC_PRINTF(2, 3);

static void
demo_window_error(DemoWindow *win, const gchar *format, ...)
{
    va_list args;
    va_start(args, format);
    gchar *message = g_strdup_vprintf(format, args);
    va_end(args);

    g_printerr("%s\n", message);

    GtkAlertDialog *dialog = gtk_alert_dialog_new("%s", message);
    gtk_alert_dialog_show(dialog, GTK_WINDOW(win->window));
    g_object_unref(dialog);
    g_free(message);
}

/* Whether `dir` looks like the root of a PDF.js release. */
static gboolean
is_pdfjs_dir(const gchar *dir)
{
    gchar    *viewer = g_build_filename(dir, "web", "viewer.html", NULL);
    gboolean  found = g_file_test(viewer, G_FILE_TEST_IS_REGULAR);

    g_free(viewer);

    return found;
}

/*
 * Locate a PDF.js release: $PDFJS_DIR first, then the usual system locations.
 *
 * An explicit $PDFJS_DIR is handed back as-is, even if it looks wrong, so that
 * ServoGtkPdfServer can say exactly what is wrong with it. The candidates we
 * guess at are filtered, since "not a PDF.js directory" is the expected answer
 * for most of them.
 */
static gchar *
find_pdfjs_dir(void)
{
    const gchar *from_env = g_getenv("PDFJS_DIR");

    if (from_env != NULL && *from_env != '\0') {
        return g_strdup(from_env);
    }

    for (gsize i = 0; PDFJS_SEARCH_PATH[i] != NULL; i++) {
        if (is_pdfjs_dir(PDFJS_SEARCH_PATH[i])) {
            return g_strdup(PDFJS_SEARCH_PATH[i]);
        }
    }

    return NULL;
}

/*
 * Bring up the loopback HTTP server that hosts PDF.js. PDF.js needs a real HTTP
 * origin — over file:// its worker and module scripts do not load — so the
 * viewer and the document are both served from 127.0.0.1 on an ephemeral port.
 */
static gboolean
ensure_pdf_server(DemoWindow *demo)
{
    if (demo->server != NULL) {
        return TRUE;
    }

    gchar *pdfjs_dir = find_pdfjs_dir();
    if (pdfjs_dir == NULL) {
        demo_window_error(demo,
                          "No PDF.js distribution found.\n\n"
                          "Set PDFJS_DIR to the root of a PDF.js release: the "
                          "directory containing build/ and web/.");
        return FALSE;
    }

    /* No documents_dir: each picked file is published individually below, so
     * nothing else on disk becomes reachable. The server validates the
     * directory and reports precisely what is wrong with it. */
    GError *error = NULL;

    demo->server = servo_gtk_pdf_server_new(pdfjs_dir, NULL, &error);
    g_free(pdfjs_dir);

    if (demo->server == NULL) {
        demo_window_error(demo, "%s", error->message);
        g_clear_error(&error);
        return FALSE;
    }

    /*
     * Servo re-evaluates CSP for the shadow content of <input type="range"> on
     * every restyle, and PDF.js's viewer has five of them — enough to saturate
     * the script thread, so pages never finish painting. Widening style-src
     * avoids that. It relaxes a security control, so the library leaves it off
     * by default; it is justified here because this server is on loopback and
     * only serves files the user picked. See servo-gtk-pdf-server.h.
     */
    servo_gtk_pdf_server_set_relax_style_csp(demo->server, TRUE);

    /*
     * Trim the viewer for an embedded webview. maxCanvasPixels matters most
     * here: this build rasterises pages on the CPU, so an unbounded high-zoom
     * canvas is both slow and memory-hungry.
     */
    if (!servo_gtk_pdf_server_set_viewer_preferences(
            demo->server,
            "{"
            "  \"enableScripting\": false,"
            "  \"enableXfa\": false,"
            "  \"sidebarViewOnLoad\": 0,"
            "  \"annotationEditorMode\": -1,"
            "  \"maxCanvasPixels\": 16777216,"
            "  \"defaultZoomValue\": \"page-width\""
            "}",
            &error)) {
        /* Not fatal — the viewer simply keeps its own defaults. */
        g_warning("viewer preferences rejected: %s", error->message);
        g_clear_error(&error);
    }

    /* PDF.js keeps its own toolbar here. Pass FALSE for a chromeless viewer,
     * which suits an application that provides the controls itself. */
    servo_gtk_pdf_server_set_toolbar_visible(demo->server, TRUE);

    /* Owned by the server object, so nothing to free. */
    g_print("PDF server listening on %s\n",
            servo_gtk_pdf_server_get_origin(demo->server));

    return TRUE;
}

/* Publish one file and point the tab's web view at the PDF.js viewer for it. */
static void
open_pdf(DemoTab *tab, const gchar *path)
{
    DemoWindow *win = tab->win;

    if (!ensure_pdf_server(win)) {
        return;
    }

    GError *error = NULL;
    gchar  *document = servo_gtk_pdf_server_add_document(win->server, path, NULL, &error);

    if (document == NULL) {
        demo_window_error(win, "%s", error->message);
        g_clear_error(&error);
        return;
    }

    gchar *uri = servo_gtk_pdf_server_get_viewer_url(win->server, document,
                                                     "zoom=page-width");
    g_free(document);

    if (uri == NULL) {
        demo_window_error(win, "Could not build a viewer URL for \"%s\".", path);
        return;
    }

    servo_gtk_web_view_load_uri(tab->web_view, uri);
    g_free(uri);

    /* Printing spools this same file, so keep it for the Print button. */
    g_free(tab->current_pdf);
    tab->current_pdf = g_strdup(path);
    if (tab->print_button != NULL) {
        gtk_widget_set_sensitive(tab->print_button, TRUE);
    }
}

/* Report how a print request went; cancelling is not worth a dialog. */
static void
on_print_result(ServoGtkWebView *web_view,
                gboolean         printed,
                const gchar     *error,
                gpointer         user_data)
{
    DemoTab *tab = user_data;

    (void) web_view;

    if (error != NULL) {
        demo_window_error(tab->win, "%s", error);
    } else if (printed) {
        g_print("PDF sent to the printer\n");
    }
}

/*
 * "Print" clicked: hand the open PDF to the widget, which asks for a printer
 * and spools the file itself. The demo does not care how that happens — the
 * platform differences live in ServoGtkWebView.
 */
static void
on_print_clicked(GtkButton *button, gpointer user_data)
{
    DemoTab *tab = user_data;

    (void) button;

    if (tab->current_pdf == NULL) {
        demo_window_error(tab->win, "Open a PDF first.");
        return;
    }

    /* The widget holds a reference to the web view until the result is
     * delivered, and the web view owns `tab`, so `tab` outlives the call. */
    servo_gtk_web_view_print_pdf(tab->web_view, tab->current_pdf,
                                 on_print_result, tab);
}

/*
 * The file chooser finished. `user_data` is a strong reference to the tab's web
 * view, which keeps the DemoTab it owns alive for as long as the dialog is up.
 */
static void
on_pdf_chosen(GObject *source, GAsyncResult *result, gpointer user_data)
{
    ServoGtkWebView *web_view = user_data;
    DemoTab         *tab = g_object_get_data(G_OBJECT(web_view), "demo-tab");
    GError          *error = NULL;
    GFile           *file = gtk_file_dialog_open_finish(GTK_FILE_DIALOG(source), result, &error);

    if (file == NULL) {
        /* Dismissing the chooser is not worth an error dialog. */
        if (error != NULL && !g_error_matches(error, GTK_DIALOG_ERROR, GTK_DIALOG_ERROR_DISMISSED)) {
            g_printerr("Open PDF: %s\n", error->message);
        }
        g_clear_error(&error);
        g_object_unref(web_view);
        return;
    }

    /* The tab may have been closed while the chooser was up: its web view is
     * then kept alive only by our reference and is no longer in a window. */
    if (gtk_widget_get_root(GTK_WIDGET(web_view)) == NULL) {
        g_print("tab %u: closed while choosing a PDF, ignoring it\n", tab->id);
    } else {
        gchar *path = g_file_get_path(file);
        if (path == NULL) {
            demo_window_error(tab->win, "That file is not on the local filesystem.");
        } else {
            open_pdf(tab, path);
            g_free(path);
        }
    }

    g_object_unref(file);
    g_object_unref(web_view);
}

/* "Open PDF" clicked: pick a file, then hand it to PDF.js. */
static void
on_open_pdf_clicked(GtkButton *button, gpointer user_data)
{
    DemoTab *tab = user_data;

    (void) button;

    GtkFileDialog *dialog = gtk_file_dialog_new();
    gtk_file_dialog_set_title(dialog, "Open PDF");

    GtkFileFilter *filter = gtk_file_filter_new();
    gtk_file_filter_set_name(filter, "PDF documents");
    gtk_file_filter_add_mime_type(filter, "application/pdf");
    gtk_file_filter_add_pattern(filter, "*.pdf");

    GListStore *filters = g_list_store_new(GTK_TYPE_FILE_FILTER);
    g_list_store_append(filters, filter);
    gtk_file_dialog_set_filters(dialog, G_LIST_MODEL(filters));
    gtk_file_dialog_set_default_filter(dialog, filter);
    g_object_unref(filter);
    g_object_unref(filters);

    gtk_file_dialog_open(dialog,
                         GTK_WINDOW(tab->win->window),
                         NULL,
                         on_pdf_chosen,
                         g_object_ref(tab->web_view));
    g_object_unref(dialog);
}

/* Navigate the web view to the URL typed in the entry (Enter pressed). */
static void
on_url_entry_activate(GtkEntry *entry, gpointer user_data)
{
    ServoGtkWebView *web_view = SERVO_GTK_WEB_VIEW(user_data);
    const gchar     *text = gtk_editable_get_text(GTK_EDITABLE(entry));

    if (text == NULL || *text == '\0') {
        return;
    }

    /*
     * Servo drops URLs it can't parse, so a bare host like "example.com" would
     * silently do nothing. If no scheme was typed, assume https://.
     */
    gchar *scheme = g_uri_parse_scheme(text);
    if (scheme == NULL) {
        gchar *uri = g_strconcat("https://", text, NULL);
        servo_gtk_web_view_load_uri(web_view, uri);
        g_free(uri);
    } else {
        g_free(scheme);
        servo_gtk_web_view_load_uri(web_view, text);
    }
}

/* Result of an evaluate_script call: log the returned JSON or the error. */
static void
on_script_result(ServoGtkWebView *web_view,
                 const gchar     *result_json,
                 const gchar     *error,
                 gpointer         user_data)
{
    (void) web_view;
    (void) user_data;

    if (error != NULL) {
        g_printerr("Script error: %s\n", error);
    } else {
        g_print("Recolored h1 elements: %s\n", result_json != NULL ? result_json : "(null)");
    }
}

/*
 * A color was picked: inject a small script that sets `color` on every <h1> in
 * the page. The script returns the number of elements it touched, which is
 * delivered as JSON to on_script_result().
 */
static void
on_color_set(GtkColorButton *button, gpointer user_data)
{
    ServoGtkWebView *web_view = SERVO_GTK_WEB_VIEW(user_data);
    GdkRGBA          rgba;

    gtk_color_chooser_get_rgba(GTK_COLOR_CHOOSER(button), &rgba);

    /* gdk_rgba_to_string() yields a CSS-valid "rgb(...)"/"rgba(...)" literal
     * with no single quotes, so it embeds safely in the string below. */
    gchar *color = gdk_rgba_to_string(&rgba);
    gchar *script = g_strdup_printf(
        "(function () {"
        "  var hs = document.querySelectorAll('h1');"
        "  for (var i = 0; i < hs.length; i++) { hs[i].style.color = '%s'; }"
        "  return hs.length;"
        "})();",
        color);

    servo_gtk_web_view_evaluate_script(web_view, script, on_script_result, NULL);

    g_free(script);
    g_free(color);
}

/*
 * Short text for a tab: the host of `uri`, or the URI itself for schemes that
 * have none (about:, data:, file:).
 */
static gchar *
tab_title_for_uri(const gchar *uri)
{
    GUri *parsed = g_uri_parse(uri, G_URI_FLAGS_NONE, NULL);

    if (parsed != NULL) {
        const gchar *host = g_uri_get_host(parsed);
        gchar       *title = (host != NULL && *host != '\0') ? g_strdup(host) : NULL;

        g_uri_unref(parsed);
        if (title != NULL) {
            return title;
        }
    }

    return g_strdup(uri);
}

/*
 * The page wants to navigate. Returning TRUE stops it; a real browser would
 * hand a mailto: link to the mail client here instead of loading it.
 */
static gboolean
on_web_view_decide_navigation(ServoGtkWebView *web_view, const gchar *uri, gpointer user_data)
{
    DemoTab  *tab = user_data;
    gboolean  block = g_str_has_prefix(uri, "mailto:");

    (void) web_view;

    g_print("tab %u: navigation to %s %s\n", tab->id, uri, block ? "blocked" : "allowed");

    return block;
}

/*
 * Customise the context menu the engine proposes: on a link, offer opening it
 * in a new tab (win.open-in-new-tab, with the link as target), and drop
 * "Select All" to show that entries can go as well. Returning FALSE shows the
 * edited menu.
 */
static gboolean
on_web_view_context_menu(ServoGtkWebView          *web_view,
                         GMenu                    *menu,
                         ServoGtkContextMenuFlags  flags,
                         const gchar              *link_uri,
                         const gchar              *image_uri,
                         gpointer                  user_data)
{
    (void) web_view;
    (void) image_uri;
    (void) user_data;

    servo_gtk_context_menu_remove(menu, SERVO_GTK_CONTEXT_MENU_ACTION_SELECT_ALL);

    if ((flags & SERVO_GTK_CONTEXT_MENU_LINK) && link_uri != NULL) {
        GMenu     *section = g_menu_new();
        GMenuItem *item = g_menu_item_new("Open Link in New Tab", NULL);

        g_menu_item_set_action_and_target_value(item, "win.open-in-new-tab",
                                                g_variant_new_string(link_uri));
        g_menu_append_item(section, item);
        g_menu_prepend_section(menu, NULL, G_MENU_MODEL(section));
        g_object_unref(item);
        g_object_unref(section);
    }

    return FALSE;
}

/* Page load progress: print it, the way a browser would drive a spinner. */
static void
on_web_view_load_changed(ServoGtkWebView *web_view, ServoGtkLoadEvent load_event, gpointer user_data)
{
    DemoTab    *tab = user_data;
    const char *name = load_event == SERVO_GTK_LOAD_STARTED     ? "started"
                     : load_event == SERVO_GTK_LOAD_HEAD_PARSED ? "head parsed"
                     :                                            "finished";

    g_print("tab %u: load %s (is-loading=%s)\n", tab->id, name,
            servo_gtk_web_view_is_loading(web_view) ? "true" : "false");
}

/* The web view navigated to a new URL: print it and reflect it in the tab. */

/* The tab: the page's favicon and title (its host until it has one), with a
 * microphone while the page uses it -- the indicator a browser shows. */
static void
tab_update_label(DemoTab *tab, ServoGtkWebView *web_view)
{
    const gchar *uri = servo_gtk_web_view_get_uri(web_view);
    const gchar *page_title = servo_gtk_web_view_get_title(web_view);
    GdkTexture  *favicon = servo_gtk_web_view_get_favicon(web_view);
    gchar       *title;
    gchar       *text;
    gchar       *tooltip;

    if (tab->tab_icon != NULL) {
        gtk_image_set_from_paintable(GTK_IMAGE(tab->tab_icon), GDK_PAINTABLE(favicon));
        gtk_widget_set_visible(tab->tab_icon, favicon != NULL);
    }
    if (tab->tab_label == NULL || uri == NULL) {
        return;
    }
    title = (page_title != NULL && *page_title != '\0') ? g_strdup(page_title)
                                                        : tab_title_for_uri(uri);
    text = servo_gtk_web_view_get_microphone_active(web_view)
               ? g_strconcat("\U0001F3A4 ", title, NULL)
               : g_strdup(title);
    tooltip = (page_title != NULL && *page_title != '\0')
                  ? g_strdup_printf("%s\n%s", page_title, uri)
                  : g_strdup(uri);
    gtk_label_set_text(GTK_LABEL(tab->tab_label), text);
    gtk_widget_set_tooltip_text(tab->tab_label, tooltip);
    g_free(tooltip);
    g_free(text);
    g_free(title);
}

static void
on_web_view_uri_changed(ServoGtkWebView *web_view, const gchar *uri, gpointer user_data)
{
    DemoTab *tab = user_data;

    (void) web_view;

    g_print("tab %u: URL changed: %s\n", tab->id, uri != NULL ? uri : "(null)");

    if (uri == NULL) {
        return;
    }

    if (tab->url_entry != NULL) {
        gtk_editable_set_text(GTK_EDITABLE(tab->url_entry), uri);
    }
    tab_update_label(tab, web_view);
}

/* The page started or stopped using the microphone: mark the tab. */
static void
on_web_view_microphone_active(GObject *object, GParamSpec *pspec, gpointer data)
{
    DemoTab *tab = data;

    (void) pspec;
    g_print("tab %u: microphone %s\n", tab->id,
            servo_gtk_web_view_get_microphone_active(SERVO_GTK_WEB_VIEW(object)) ? "in use" : "released");
    tab_update_label(tab, SERVO_GTK_WEB_VIEW(object));
}

/* The page's title or favicon changed: show it in the tab. */
static void
on_web_view_title_or_favicon(GObject *object, GParamSpec *pspec, gpointer data)
{
    DemoTab *tab = data;

    if (g_strcmp0(g_param_spec_get_name(pspec), "title") == 0) {
        const gchar *title = servo_gtk_web_view_get_title(SERVO_GTK_WEB_VIEW(object));

        g_print("tab %u: title: %s\n", tab->id, title != NULL ? title : "(none)");
    }
    tab_update_label(tab, SERVO_GTK_WEB_VIEW(object));
}

/* ------------------------------------------------------------------------
 * Tabs
 *
 * Every tab owns one ServoGtkWebView, and with it one Servo webview, painter,
 * WebRender instance and CPU framebuffer. Closing a tab is what exercises the
 * teardown path: the web view's dispose calls servo_webview_free(). The log
 * lines below mark each step, and the live count must drop back to what it
 * was before the tab was opened.
 * ------------------------------------------------------------------------ */

/* Last reference to the web view gone: its DemoTab goes with it. */
static void
demo_tab_free(gpointer data)
{
    DemoTab *tab = data;

    live_web_views--;
    g_print("tab %u: web view finalized, DemoTab freed (%u web views alive)\n",
            tab->id, live_web_views);

    /* The tab label belongs to the notebook, not to the page, and can outlive
     * the web view; its weak pointer must not write into a freed DemoTab. */
    if (tab->tab_icon != NULL) {
        g_object_remove_weak_pointer(G_OBJECT(tab->tab_icon), (gpointer *) &tab->tab_icon);
    }
    if (tab->tab_label != NULL) {
        g_object_remove_weak_pointer(G_OBJECT(tab->tab_label), (gpointer *) &tab->tab_label);
    }
    if (tab->url_entry != NULL) {
        g_object_remove_weak_pointer(G_OBJECT(tab->url_entry), (gpointer *) &tab->url_entry);
    }
    if (tab->print_button != NULL) {
        g_object_remove_weak_pointer(G_OBJECT(tab->print_button), (gpointer *) &tab->print_button);
    }

    g_free(tab->current_pdf);
    g_free(tab);
}

/* Emitted from the web view's dispose, which is where it frees its engine. */
static void
on_web_view_destroy(GtkWidget *widget, gpointer user_data)
{
    DemoTab *tab = user_data;

    (void) widget;

    g_print("tab %u: web view disposed, Servo webview freed\n", tab->id);
}

static void
close_tab(DemoTab *tab)
{
    /* Copied out first: removing the page usually finalizes the web view on
     * the spot, and `tab` is freed with it. */
    DemoWindow  *win = tab->win;
    GtkNotebook *notebook = GTK_NOTEBOOK(win->notebook);
    gint         page_num = gtk_notebook_page_num(notebook, tab->page);

    if (page_num < 0) {
        return;
    }

    g_print("tab %u: closing\n", tab->id);
    /* Drops the notebook's reference to the page, and with it the page's
     * reference to the web view. Unless an asynchronous call is still holding
     * the view, it is disposed right here. */
    gtk_notebook_remove_page(notebook, page_num);
    /*
     * The window stays open with no tabs: Servo keeps running while the
     * application does, so the new-tab button still gives a working one.
     */
}

static void
on_close_tab_clicked(GtkButton *button, gpointer user_data)
{
    (void) button;

    close_tab(user_data);
}

/* Build one tab: URL bar, the web view in a scrolled window, and its label. */
static DemoTab *
add_tab(DemoWindow *win, const gchar *uri)
{
    GtkWidget  *page;
    GtkWidget  *url_bar;
    GtkWidget  *back_button;
    GtkWidget  *forward_button;
    GtkWidget  *reload_button;
    GtkWidget  *url_entry;
    GtkWidget  *color_button;
    GtkWidget  *pdf_button;
    GtkWidget  *print_button;
    GtkWidget  *web_view;
    GtkWidget  *scrolled;
    GtkWidget  *tab_box;
    GtkWidget  *tab_label;
    GtkWidget  *close_button;
    DemoTab    *tab;
    gint        page_num;

    page = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);

    web_view = GTK_WIDGET(servo_gtk_web_view_new());
    gtk_widget_set_hexpand(web_view, TRUE);
    gtk_widget_set_vexpand(web_view, TRUE);

    tab = g_new0(DemoTab, 1);
    tab->win = win;
    tab->web_view = SERVO_GTK_WEB_VIEW(web_view);
    tab->id = ++win->next_tab_id;
    tab->page = page;
    g_object_set_data_full(G_OBJECT(web_view), "demo-tab", tab, demo_tab_free);
    /* Borrowed: the page holds the web view, which owns `tab`. */
    g_object_set_data(G_OBJECT(page), "demo-tab", tab);
    g_signal_connect(web_view, "destroy", G_CALLBACK(on_web_view_destroy), tab);

    live_web_views++;
    g_print("tab %u: created (%u web views alive)\n", tab->id, live_web_views);

    /* URL bar: back, forward and reload, then type an address and press
     * Enter to navigate; a color button on
     * the same row recolors every <h1> in the page. */
    url_bar = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 6);
    gtk_widget_set_margin_start(url_bar, 12);
    gtk_widget_set_margin_end(url_bar, 12);
    gtk_widget_set_margin_top(url_bar, 6);
    gtk_widget_set_margin_bottom(url_bar, 6);

    /* Back, forward and reload, left of the address. Back and forward are
     * only sensitive while the web view's history has somewhere to go. */
    back_button = gtk_button_new_from_icon_name("go-previous-symbolic");
    gtk_widget_set_tooltip_text(back_button, "Back (Alt+Left)");
    g_object_bind_property(web_view, "can-go-back", back_button, "sensitive",
                           G_BINDING_SYNC_CREATE);
    g_signal_connect_object(back_button, "clicked",
                            G_CALLBACK(servo_gtk_web_view_go_back), web_view,
                            G_CONNECT_SWAPPED);
    gtk_box_append(GTK_BOX(url_bar), back_button);

    forward_button = gtk_button_new_from_icon_name("go-next-symbolic");
    gtk_widget_set_tooltip_text(forward_button, "Forward (Alt+Right)");
    g_object_bind_property(web_view, "can-go-forward", forward_button, "sensitive",
                           G_BINDING_SYNC_CREATE);
    g_signal_connect_object(forward_button, "clicked",
                            G_CALLBACK(servo_gtk_web_view_go_forward), web_view,
                            G_CONNECT_SWAPPED);
    gtk_box_append(GTK_BOX(url_bar), forward_button);

    reload_button = gtk_button_new_from_icon_name("view-refresh-symbolic");
    gtk_widget_set_tooltip_text(reload_button, "Reload (F5)");
    g_signal_connect_object(reload_button, "clicked",
                            G_CALLBACK(servo_gtk_web_view_reload), web_view,
                            G_CONNECT_SWAPPED);
    gtk_box_append(GTK_BOX(url_bar), reload_button);

    url_entry = gtk_entry_new();
    gtk_entry_set_placeholder_text(GTK_ENTRY(url_entry), "Enter URL and press Enter");
    gtk_editable_set_text(GTK_EDITABLE(url_entry), uri);
    gtk_widget_set_hexpand(url_entry, TRUE);
    g_signal_connect(url_entry, "activate", G_CALLBACK(on_url_entry_activate), web_view);
    gtk_box_append(GTK_BOX(url_bar), url_entry);
    tab->url_entry = url_entry;
    g_object_add_weak_pointer(G_OBJECT(url_entry), (gpointer *) &tab->url_entry);

    color_button = gtk_color_button_new();
    gtk_widget_set_tooltip_text(color_button, "Set the color of all <h1> headings");
    g_signal_connect(color_button, "color-set", G_CALLBACK(on_color_set), web_view);
    gtk_box_append(GTK_BOX(url_bar), color_button);

    /* "Open PDF" serves the picked file, and PDF.js itself, from the window's
     * loopback HTTP server. */
    pdf_button = gtk_button_new_with_mnemonic("Open _PDF");
    gtk_widget_set_tooltip_text(pdf_button, "Open a PDF file in the PDF.js viewer");
    g_signal_connect(pdf_button, "clicked", G_CALLBACK(on_open_pdf_clicked), tab);
    gtk_box_append(GTK_BOX(url_bar), pdf_button);

    /* Only offered where the widget has a printing backend, and insensitive
     * until there is a document to print. */
    if (servo_gtk_web_view_can_print()) {
        print_button = gtk_button_new_with_mnemonic("P_rint");
        gtk_widget_set_tooltip_text(print_button,
                                    "Send the open PDF straight to a printer, unmodified");
        gtk_widget_set_sensitive(print_button, FALSE);
        g_signal_connect(print_button, "clicked", G_CALLBACK(on_print_clicked), tab);
        gtk_box_append(GTK_BOX(url_bar), print_button);
        tab->print_button = print_button;
        g_object_add_weak_pointer(G_OBJECT(print_button), (gpointer *) &tab->print_button);
    }

    gtk_box_append(GTK_BOX(page), url_bar);

    /* Print and reflect URL changes reported by Servo (navigation, redirects). */
    g_signal_connect(web_view, "uri-changed", G_CALLBACK(on_web_view_uri_changed), tab);
    g_signal_connect(web_view, "notify::microphone-active",
                     G_CALLBACK(on_web_view_microphone_active), tab);
    g_signal_connect(web_view, "notify::title",
                     G_CALLBACK(on_web_view_title_or_favicon), tab);
    g_signal_connect(web_view, "notify::favicon",
                     G_CALLBACK(on_web_view_title_or_favicon), tab);
    g_signal_connect(web_view, "load-changed", G_CALLBACK(on_web_view_load_changed), tab);
    g_signal_connect(web_view, "decide-navigation",
                     G_CALLBACK(on_web_view_decide_navigation), tab);
    g_signal_connect(web_view, "context-menu", G_CALLBACK(on_web_view_context_menu), tab);

    /*
     * ServoGtkWebView implements GtkScrollable, so putting it in a
     * GtkScrolledWindow is all that is needed to get real scrollbars: the
     * widget keeps the adjustments in step with whatever the page scrolls.
     */
    scrolled = gtk_scrolled_window_new();
    gtk_scrolled_window_set_policy(GTK_SCROLLED_WINDOW(scrolled),
                                   GTK_POLICY_AUTOMATIC, GTK_POLICY_AUTOMATIC);
    gtk_widget_set_hexpand(scrolled, TRUE);
    gtk_widget_set_vexpand(scrolled, TRUE);
    gtk_scrolled_window_set_child(GTK_SCROLLED_WINDOW(scrolled), web_view);
    gtk_box_append(GTK_BOX(page), scrolled);

    /* Tab label: the page's favicon and title (its host until the page
     * has one), and a button that closes the tab. */
    tab_box = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 4);

    tab->tab_icon = gtk_image_new();
    gtk_image_set_pixel_size(GTK_IMAGE(tab->tab_icon), 16);
    gtk_widget_set_visible(tab->tab_icon, FALSE);
    gtk_box_append(GTK_BOX(tab_box), tab->tab_icon);
    g_object_add_weak_pointer(G_OBJECT(tab->tab_icon), (gpointer *) &tab->tab_icon);

    gchar *title = tab_title_for_uri(uri);
    tab_label = gtk_label_new(title);
    g_free(title);
    gtk_label_set_ellipsize(GTK_LABEL(tab_label), PANGO_ELLIPSIZE_END);
    /* An ellipsized label asks only for the width of "...", and the
     * notebook gives it no more: reserve room for the start of a title. */
    gtk_label_set_width_chars(GTK_LABEL(tab_label), 16);
    gtk_label_set_max_width_chars(GTK_LABEL(tab_label), 24);
    gtk_widget_set_tooltip_text(tab_label, uri);
    gtk_box_append(GTK_BOX(tab_box), tab_label);
    tab->tab_label = tab_label;
    g_object_add_weak_pointer(G_OBJECT(tab_label), (gpointer *) &tab->tab_label);

    close_button = gtk_button_new_from_icon_name("window-close-symbolic");
    gtk_button_set_has_frame(GTK_BUTTON(close_button), FALSE);
    gtk_widget_set_tooltip_text(close_button, "Close tab (Ctrl+W)");
    g_signal_connect(close_button, "clicked", G_CALLBACK(on_close_tab_clicked), tab);
    gtk_box_append(GTK_BOX(tab_box), close_button);

    page_num = gtk_notebook_append_page(GTK_NOTEBOOK(win->notebook), page, tab_box);
    gtk_notebook_set_tab_reorderable(GTK_NOTEBOOK(win->notebook), page, TRUE);
    gtk_notebook_set_current_page(GTK_NOTEBOOK(win->notebook), page_num);

    /*
     * Servo is created on the web view's first size allocation, so an initial
     * URI set here becomes the browsing context's first URL. A tab that is
     * never shown never gets an engine at all.
     */
    servo_gtk_web_view_load_uri(SERVO_GTK_WEB_VIEW(web_view), uri);

    gtk_widget_grab_focus(url_entry);

    return tab;
}

/* The tab in front, or NULL if every tab has been closed. */
static DemoTab *
current_tab(DemoWindow *win)
{
    GtkNotebook *notebook = GTK_NOTEBOOK(win->notebook);
    gint         page_num = gtk_notebook_get_current_page(notebook);

    if (page_num < 0) {
        return NULL;
    }

    return g_object_get_data(G_OBJECT(gtk_notebook_get_nth_page(notebook, page_num)),
                             "demo-tab");
}

static void
on_new_tab_action(GSimpleAction *action, GVariant *parameter, gpointer user_data)
{
    (void) action;
    (void) parameter;

    add_tab(user_data, "https://servo.org");
}

/* win.open-in-new-tab("uri"), offered by the context menu on links. */
static void
on_open_in_new_tab_action(GSimpleAction *action, GVariant *parameter, gpointer user_data)
{
    (void) action;

    add_tab(user_data, g_variant_get_string(parameter, NULL));
}

/* win.go-back, win.go-forward, win.reload: act on the tab in front. */
static void
on_go_back_action(GSimpleAction *action, GVariant *parameter, gpointer user_data)
{
    DemoTab *tab = current_tab(user_data);

    (void) action;
    (void) parameter;
    if (tab != NULL) {
        servo_gtk_web_view_go_back(tab->web_view);
    }
}

static void
on_go_forward_action(GSimpleAction *action, GVariant *parameter, gpointer user_data)
{
    DemoTab *tab = current_tab(user_data);

    (void) action;
    (void) parameter;
    if (tab != NULL) {
        servo_gtk_web_view_go_forward(tab->web_view);
    }
}

static void
on_reload_action(GSimpleAction *action, GVariant *parameter, gpointer user_data)
{
    DemoTab *tab = current_tab(user_data);

    (void) action;
    (void) parameter;
    if (tab != NULL) {
        servo_gtk_web_view_reload(tab->web_view);
    }
}

static void
on_close_tab_action(GSimpleAction *action, GVariant *parameter, gpointer user_data)
{
    DemoTab *tab = current_tab(user_data);

    (void) action;
    (void) parameter;

    if (tab != NULL) {
        close_tab(tab);
    }
}

static void
activate(GtkApplication *app, gpointer user_data)
{
    GtkWidget  *window;
    GtkWidget  *box;
    GtkWidget  *label;
    GtkWidget  *notebook;
    GtkWidget  *new_tab_button;
    DemoWindow *win;

    static const GActionEntry win_actions[] = {
        { .name = "new-tab",   .activate = on_new_tab_action },
        { .name = "close-tab", .activate = on_close_tab_action },
        { .name = "go-back",    .activate = on_go_back_action },
        { .name = "go-forward", .activate = on_go_forward_action },
        { .name = "reload",     .activate = on_reload_action },
        { .name = "open-in-new-tab", .activate = on_open_in_new_tab_action,
          .parameter_type = "s" },
    };
    static const gchar *const new_tab_accels[]   = { "<Control>t", NULL };
    static const gchar *const close_tab_accels[] = { "<Control>w", NULL };
    static const gchar *const go_back_accels[]    = { "<Alt>Left", NULL };
    static const gchar *const go_forward_accels[] = { "<Alt>Right", NULL };
    static const gchar *const reload_accels[]     = { "F5", "<Control>r", NULL };

    (void) user_data;

    window = gtk_application_window_new(app);
    gtk_window_set_title(GTK_WINDOW(window), "Servo GTK Demo");
    gtk_window_set_default_size(GTK_WINDOW(window), 900, 600);

    win = g_new0(DemoWindow, 1);
    win->window = window;
    g_object_set_data_full(G_OBJECT(window), "demo-window", win, demo_window_free);

    g_action_map_add_action_entries(G_ACTION_MAP(window), win_actions,
                                    G_N_ELEMENTS(win_actions), win);
    gtk_application_set_accels_for_action(app, "win.new-tab", new_tab_accels);
    gtk_application_set_accels_for_action(app, "win.close-tab", close_tab_accels);
    gtk_application_set_accels_for_action(app, "win.go-back", go_back_accels);
    gtk_application_set_accels_for_action(app, "win.go-forward", go_forward_accels);
    gtk_application_set_accels_for_action(app, "win.reload", reload_accels);

    box = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);
    gtk_window_set_child(GTK_WINDOW(window), box);

    label = gtk_label_new(NULL);
    gtk_label_set_xalign(GTK_LABEL(label), 0.0);
    gtk_label_set_markup(
        GTK_LABEL(label),
        "<b>Servo GTK Demo</b>\n"
        "This demo uses libservoshell and ServoGtkWebView. "
        "Each tab is its own web view; Ctrl+T opens one, Ctrl+W closes it."
    );
    gtk_widget_set_margin_start(label, 12);
    gtk_widget_set_margin_end(label, 12);
    gtk_widget_set_margin_top(label, 12);
    gtk_widget_set_margin_bottom(label, 12);
    gtk_box_append(GTK_BOX(box), label);

    notebook = gtk_notebook_new();
    gtk_notebook_set_scrollable(GTK_NOTEBOOK(notebook), TRUE);
    gtk_widget_set_hexpand(notebook, TRUE);
    gtk_widget_set_vexpand(notebook, TRUE);
    gtk_box_append(GTK_BOX(box), notebook);
    win->notebook = notebook;

    new_tab_button = gtk_button_new_from_icon_name("list-add-symbolic");
    gtk_button_set_has_frame(GTK_BUTTON(new_tab_button), FALSE);
    gtk_widget_set_tooltip_text(new_tab_button, "New tab (Ctrl+T)");
    gtk_actionable_set_action_name(GTK_ACTIONABLE(new_tab_button), "win.new-tab");
    gtk_notebook_set_action_widget(GTK_NOTEBOOK(notebook), new_tab_button, GTK_PACK_END);

    add_tab(win, "https://servo.org");

    gtk_window_present(GTK_WINDOW(window));
}

/*
 * Where the demos keep cookies (and the rest of Servo's data) across runs: a
 * directory below the temp dir, shared by the GTK3 and GTK4 demo, unless
 * $SERVO_GTK_DATA_DIR names one. SERVO_GTK_DATA_DIR="" keeps everything in
 * memory. Returns NULL for in-memory; free the result with g_free().
 *
 * The directory also holds auth_cache.json, HTTP passwords in plain text. On
 * Unix the temp dir is shared by every user, so the name carries the user
 * name, the directory is created 0700, and one that is not a real directory
 * owned by this user and closed to others -- e.g. planted by someone else --
 * is refused rather than used. Windows' temp dir is per user already.
 */
static gchar *
demo_data_dir(void)
{
    const gchar *env = g_getenv("SERVO_GTK_DATA_DIR");
    gchar       *name;
    gchar       *dir;

    if (env != NULL) {
        return *env != '\0' ? g_strdup(env) : NULL;
    }

    name = g_strdup_printf("servo-gtk-demo-%s", g_get_user_name());
    dir = g_build_filename(g_get_tmp_dir(), name, NULL);
    g_free(name);

    if (g_mkdir_with_parents(dir, 0700) != 0) {
        g_printerr("Cannot create %s; cookies are not kept.\n", dir);
        g_free(dir);
        return NULL;
    }

#ifndef G_OS_WIN32
    {
        GStatBuf st;

        if (g_lstat(dir, &st) != 0 || !S_ISDIR(st.st_mode) ||
            st.st_uid != getuid() || (st.st_mode & 077) != 0) {
            g_printerr("%s is not a private directory of this user; "
                       "cookies are not kept.\n", dir);
            g_free(dir);
            return NULL;
        }
    }
#endif

    return dir;
}

/*
 * --allow-microphone=SITE / --deny-microphone=SITE: answer the microphone
 * question for SITE (e.g. https://example.com) without the dialog, through
 * servo_gtk_permission_set_policy(); "*" means every site. Each may be given
 * more than once.
 */
static gboolean
demo_set_microphone_policies(GVariantDict *options, const gchar *name,
                             ServoGtkPermissionPolicy policy)
{
    g_autofree const gchar **sites = NULL;
    gboolean                 ok = TRUE;

    if (!g_variant_dict_lookup(options, name, "^a&s", &sites)) {
        return TRUE;
    }
    for (const gchar **site = sites; *site != NULL; site++) {
        const gchar *uri = g_strcmp0(*site, "*") == 0 ? NULL : *site;

        if (!servo_gtk_permission_set_policy(SERVO_GTK_PERMISSION_MICROPHONE, uri, policy)) {
            g_printerr("--%s: \"%s\" is not a site, e.g. https://example.com\n", name, *site);
            ok = FALSE;
        }
    }
    return ok;
}

/* GApplication::handle-local-options: apply the microphone policies. */
static gint
on_handle_local_options(GApplication *app, GVariantDict *options, gpointer user_data)
{
    (void) app;
    (void) user_data;

    if (!demo_set_microphone_policies(options, "allow-microphone",
                                      SERVO_GTK_PERMISSION_POLICY_ALLOW) ||
        !demo_set_microphone_policies(options, "deny-microphone",
                                      SERVO_GTK_PERMISSION_POLICY_DENY)) {
        return 1;
    }
    return -1; /* go on */
}

int
main(int argc, char **argv)
{
    GtkApplication *app;
    gchar *data_dir;
    int status;

#ifdef G_OS_WIN32
    /*
     * On Windows, ask GSK for the Cairo renderer unless the user picked one.
     *
     * The web view never needs GL -- without it, Servo rasterizes on the CPU
     * and the widget blits the frames with Cairo -- but GTK4's own default
     * renderer does. On Windows GSK reaches OpenGL through libepoxy, which
     * loads ANGLE's libEGL.dll / libGLESv2.dll; on a machine with no GL those
     * are absent and GSK has nothing to fall back to before the window is up.
     * Elsewhere GSK falls back to Cairo by itself, so GL stays available to
     * the web view's GtkGLArea. GTK3 is unaffected because it draws through
     * GDI/Cairo already.
     *
     * TRUE would override a deliberate choice, so pass FALSE: GSK_RENDERER=ngl
     * in the environment still wins on machines that do have GL.
     */
    g_setenv("GSK_RENDERER", "cairo", FALSE);
#endif

    /*
     * Servo has to be initialized before the first web view exists. Cookies
     * are kept across runs in demo_data_dir(); Servo reads the directory only
     * here, so it can be freed right after.
     */
    data_dir = demo_data_dir();
    if (!servo_gtk_init(data_dir)) {
        g_printerr("Could not initialize Servo (data directory %s)\n",
                   data_dir != NULL ? data_dir : "none");
        g_free(data_dir);
        return 1;
    }
    g_free(data_dir);

    app = gtk_application_new(
        "org.example.ServoGtk4Demo",
        G_APPLICATION_DEFAULT_FLAGS
    );

    {
        static const GOptionEntry entries[] = {
            { "allow-microphone", 0, 0, G_OPTION_ARG_STRING_ARRAY, NULL,
              "Let SITE use the microphone without asking (\"*\": every site)", "SITE" },
            { "deny-microphone", 0, 0, G_OPTION_ARG_STRING_ARRAY, NULL,
              "Refuse SITE the microphone without asking (\"*\": every site)", "SITE" },
            { NULL }
        };

        g_application_add_main_option_entries(G_APPLICATION(app), entries);
    }
    g_signal_connect(app, "handle-local-options", G_CALLBACK(on_handle_local_options), NULL);
    g_signal_connect(app, "activate", G_CALLBACK(activate), NULL);

    status = g_application_run(G_APPLICATION(app), argc, argv);

    g_object_unref(app);

    /* Every window, and with it every web view, is gone by now. */
    servo_gtk_release();

    return status;
}
