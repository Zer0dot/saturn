#include "health.h"
#include <time.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <webkit2/webkit2.h>

static GtkApplication *app;
static char *profile;
static char bootstrap[1100];
static char root[32];
static gboolean ready;
static gboolean primary;

static void acknowledge(void) {
    if (!ready) {
        puts("READY");
        fflush(stdout);
        ready = TRUE;
    }
}

static gboolean save_as(WebKitDownload *download, const char *name, gpointer data) {
    GtkWidget *dialog = gtk_file_chooser_dialog_new("Save File",
        gtk_application_get_active_window(data), GTK_FILE_CHOOSER_ACTION_SAVE,
        "Cancel", GTK_RESPONSE_CANCEL, "Save", GTK_RESPONSE_ACCEPT, NULL);
    GtkFileChooser *chooser = GTK_FILE_CHOOSER(dialog);
    g_autofree char *basename = g_path_get_basename(name);
    gtk_file_chooser_set_current_name(chooser, basename);
    gtk_file_chooser_set_do_overwrite_confirmation(chooser, TRUE);
    if (gtk_dialog_run(GTK_DIALOG(dialog)) == GTK_RESPONSE_ACCEPT) {
        g_autofree char *destination = gtk_file_chooser_get_uri(chooser);
        webkit_download_set_allow_overwrite(download, TRUE);
        webkit_download_set_destination(download, destination);
    } else {
        webkit_download_cancel(download);
    }
    gtk_widget_destroy(dialog);
    return TRUE;
}

static void download_started(WebKitWebContext *context, WebKitDownload *download, gpointer data) {
    (void)context;
    WebKitWebView *view = webkit_download_get_web_view(download);
    if (view && g_object_get_data(G_OBJECT(view), "download-popup")) {
        GtkWidget *window = gtk_widget_get_toplevel(GTK_WIDGET(view));
        g_signal_connect_object(download, "finished", G_CALLBACK(gtk_widget_destroy), window,
                                G_CONNECT_SWAPPED);
    }
    g_signal_connect(download, "decide-destination", G_CALLBACK(save_as), data);
}

static void portal_done(GObject *bus, GAsyncResult *result, gpointer data) {
    g_autofree char *uri = data;
    g_autoptr(GVariant) reply = g_dbus_connection_call_finish(G_DBUS_CONNECTION(bus), result, NULL);
    if (!reply)
        gtk_show_uri_on_window(gtk_application_get_active_window(app), uri, GDK_CURRENT_TIME, NULL);
}

static void open_external(const char *uri) {
    // The packaged filesystem has no host browser or application registry.
    GDBusConnection *bus = g_application_get_dbus_connection(G_APPLICATION(app));
    if (!bus) {
        gtk_show_uri_on_window(gtk_application_get_active_window(app), uri, GDK_CURRENT_TIME, NULL);
        return;
    }
    g_dbus_connection_call(bus, "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.OpenURI", "OpenURI", g_variant_new("(ssa{sv})", "", uri, NULL),
        G_VARIANT_TYPE("(o)"), G_DBUS_CALL_FLAGS_NONE, -1, NULL, portal_done, g_strdup(uri));
}

static void open_window(const char *uri, gboolean github);

static gboolean preview(const char *uri) {
    const char prefix[] = "http://app-";
    if (!g_str_has_prefix(uri, prefix))
        return FALSE;
    const char *id = uri + strlen(prefix);
    if (strlen(id) < 37 || id[36] != '.' || !g_str_has_prefix(id + 37, root + strlen("http://")))
        return FALSE;
    g_autofree char *uuid = g_strndup(id, 36);
    return g_uuid_string_is_valid(uuid);
}

static gboolean local_path(const char *uri, const char *path) {
    if (!g_str_has_prefix(uri, root))
        return FALSE;
    const char *relative = uri + strlen(root);
    size_t length = strcspn(relative, "?#");
    return length == strlen(path) && !strncmp(relative, path, length);
}

static gboolean mcp_launch(const char *uri) {
    return g_str_has_prefix(uri, root) &&
           g_regex_match_simple("^(c/[A-Za-z0-9_-]{1,64}/)?api/v1/mcp/oauth/launch#[0-9a-f]{64}\\z",
                                uri + strlen(root), 0, 0);
}

static gboolean github_start(const char *uri) {
    return local_path(uri, "api/v1/auth/github/start") || local_path(uri, "api/v1/auth/github/app/new");
}

static gboolean github_route(const char *uri) {
    return g_str_has_prefix(uri, "https://github.com/") || github_start(uri) ||
           local_path(uri, "api/v1/auth/github/callback") ||
           local_path(uri, "api/v1/auth/github/app/callback") || local_path(uri, "");
}

static gboolean local_blob(const char *uri) {
    return g_str_has_prefix(uri, "blob:") && g_str_has_prefix(uri + 5, root);
}

static gboolean attachment(WebKitURIResponse *resource) {
    SoupMessageHeaders *headers = webkit_uri_response_get_http_headers(resource);
    g_autofree char *disposition = NULL;
    return headers && soup_message_headers_get_content_disposition(headers, &disposition, NULL) &&
           disposition && !g_ascii_strcasecmp(disposition, "attachment");
}

static gboolean canvas_page(const char *uri);

static gboolean decide(WebKitWebView *view, WebKitPolicyDecision *decision,
                       WebKitPolicyDecisionType type, gpointer data) {
    (void)data;
    gboolean github = g_object_get_data(G_OBJECT(view), "github") != NULL;
    if (type == WEBKIT_POLICY_DECISION_TYPE_RESPONSE) {
        WebKitResponsePolicyDecision *response = WEBKIT_RESPONSE_POLICY_DECISION(decision);
        if (!webkit_response_policy_decision_is_main_frame_main_resource(response))
            return FALSE;
        WebKitURIResponse *resource = webkit_response_policy_decision_get_response(response);
        const char *uri = webkit_uri_response_get_uri(resource);
        if (github && github_route(uri))
            return FALSE;
        if (!github && (g_str_has_prefix(uri, root) || (ready && (preview(uri) || local_blob(uri)))) &&
            (ready || webkit_uri_response_get_status_code(resource) == 200)) {
            if (local_blob(uri) || attachment(resource) ||
                !webkit_response_policy_decision_is_mime_type_supported(response)) {
                // Policy interruption can emit load-failed before download-started.
                if (!gtk_widget_get_visible(gtk_widget_get_toplevel(GTK_WIDGET(view))))
                    g_object_set_data(G_OBJECT(view), "download-popup", GINT_TO_POINTER(1));
                webkit_policy_decision_download(decision);
                return TRUE;
            }
            return FALSE;
        }
    } else {
        WebKitNavigationAction *action = webkit_navigation_policy_decision_get_navigation_action(
            WEBKIT_NAVIGATION_POLICY_DECISION(decision));
        const char *uri = webkit_uri_request_get_uri(webkit_navigation_action_get_request(action));
        if (github) {
            if (type != WEBKIT_POLICY_DECISION_TYPE_NEW_WINDOW_ACTION && github_route(uri))
                return FALSE;
        } else if (ready && type == WEBKIT_POLICY_DECISION_TYPE_NAVIGATION_ACTION &&
                   !strcmp(uri, "about:srcdoc") && canvas_page(webkit_web_view_get_uri(view))) {
            // WebKitGTK asks for iframe srcdoc as a navigation, not a response.
            return FALSE;
        } else if (ready && mcp_launch(uri)) {
            if (canvas_page(webkit_web_view_get_uri(view)) && webkit_navigation_action_is_user_gesture(action))
                open_external(uri);
        } else if (ready && github_start(uri)) {
            // The manifest POST and callback need the same WebKit session.
            const char *source = webkit_web_view_get_uri(view);
            if (source && g_str_has_prefix(source, root) && webkit_navigation_action_is_user_gesture(action))
                open_window(uri, TRUE);
        } else if (g_str_has_prefix(uri, root) || (ready && (preview(uri) || local_blob(uri)))) {
            return FALSE;
        } else if (ready && webkit_navigation_action_is_user_gesture(action) &&
                   (g_str_has_prefix(uri, "https://") || g_str_has_prefix(uri, "http://")) &&
                   !strstr(uri, "#operator=")) {
            open_external(uri);
        }
    }
    webkit_policy_decision_ignore(decision);
    return TRUE;
}

typedef struct {
    guint key;
    guint modifiers;
} Shortcut;

static Shortcut new_window = { GDK_KEY_t, GDK_CONTROL_MASK };
static Shortcut close_window = { GDK_KEY_w, GDK_CONTROL_MASK };

static Shortcut zoom_in = { GDK_KEY_plus, GDK_CONTROL_MASK };
static Shortcut zoom_out = { GDK_KEY_minus, GDK_CONTROL_MASK };
static Shortcut reset_zoom = { GDK_KEY_0, GDK_CONTROL_MASK };

static guint web_key(const char *name) {
    if (g_utf8_strlen(name, -1) == 1)
        return gdk_unicode_to_keyval(g_utf8_get_char(name));
    static const struct { const char *name; guint key; } named[] = {
        { "Enter", GDK_KEY_Return }, { "Backspace", GDK_KEY_BackSpace },
        { "ArrowLeft", GDK_KEY_Left }, { "ArrowRight", GDK_KEY_Right },
        { "ArrowUp", GDK_KEY_Up }, { "ArrowDown", GDK_KEY_Down },
        { "PageUp", GDK_KEY_Page_Up }, { "PageDown", GDK_KEY_Page_Down },
    };
    for (size_t i = 0; i < G_N_ELEMENTS(named); i++)
        if (!strcmp(name, named[i].name))
            return named[i].key;
    return gdk_keyval_from_name(name);
}

static Shortcut shortcut(JSCValue *message, guint index, guint fallback) {
    g_autoptr(JSCValue) key = jsc_value_object_get_property_at_index(message, index);
    g_autoptr(JSCValue) mask = jsc_value_object_get_property_at_index(message, index + 1);
    if (!jsc_value_is_string(key))
        return (Shortcut){ fallback, GDK_CONTROL_MASK };
    g_autofree char *name = jsc_value_to_string(key);
    int bits = jsc_value_to_int32(mask);
    return (Shortcut){ web_key(name), (bits & 1 ? GDK_CONTROL_MASK : 0) |
        (bits & 2 ? GDK_MOD1_MASK : 0) | (bits & 4 ? GDK_SHIFT_MASK : 0) };
}

static gboolean canvas_page(const char *uri) {
    if (!uri || !g_str_has_prefix(uri, root))
        return FALSE;
    const char *path = uri + strlen(root);
    if (!g_str_has_prefix(path, "c/"))
        return local_path(uri, "");
    const char *id = path + 2;
    size_t n = strspn(id, G_CSET_A_2_Z G_CSET_a_2_z G_CSET_DIGITS "_-");
    const char *suffix = id + n;
    if (*suffix == '/')
        suffix++;
    return n >= 1 && n <= 64 && (!*suffix || *suffix == '?' || *suffix == '#');
}

// The WebView can be unresponsive. Keep recovery controls and the watchdog
// on GTK's main loop, and never synchronously consult the page to copy.
typedef struct {
    WebKitWebView *view;
    GtkWindow *window;
    GtkWidget *banner;
    GtkButton *copy;
    Health *health;
    guint timer;
    uint64_t epoch;
    gboolean navigating;
    gboolean dead;
} Monitor;

static double seconds(void) {
    struct timespec now;
    clock_gettime(CLOCK_BOOTTIME, &now); // Include suspend so we can discard gaps.
    return now.tv_sec + now.tv_nsec * 1e-9;
}

static Monitor *monitor_for(gpointer view) {
    return g_object_get_data(G_OBJECT(view), "monitor");
}

static gboolean current(Monitor *m) {
    return m && m->epoch && !m->navigating && canvas_page(webkit_web_view_get_uri(m->view));
}

// WebKit can blank the active URI just after web-process-terminated.
static gboolean recovery_available(Monitor *m) {
    return m && !m->navigating && (m->dead || current(m)) && health_warning(m->health);
}

static void refresh_banner(Monitor *m) {
    gboolean show = recovery_available(m);
    if (show != gtk_widget_get_visible(m->banner)) {
        gtk_button_set_label(m->copy, "Copy diagnostics");
        gtk_widget_set_visible(m->banner, show);
        if (!show)
            gtk_widget_grab_focus(GTK_WIDGET(m->view));
        gtk_window_set_title(m->window, show ? "Saturn – Recovery" : "Saturn");
    }
}

static void copy_diagnostics(Monitor *m) {
    g_autofree char *text = health_copy(m->health);
    if (text)
        gtk_clipboard_set_text(gtk_clipboard_get(GDK_SELECTION_CLIPBOARD), text, -1);
    gtk_button_set_label(m->copy, text ? "Copied" : "Unavailable");
}

static const char *health_string(JSCValue *value, char text[257]) {
    if (!value || !jsc_value_is_string(value))
        return NULL;
    // Only the isolated script can post. Check again, including embedded NULs.
    g_autoptr(GBytes) bytes = jsc_value_to_string_as_bytes(value);
    gsize n;
    const char *data = g_bytes_get_data(bytes, &n);
    if (!n || n > 256 || memchr(data, 0, n))
        return NULL;
    memcpy(text, data, n);
    text[n] = 0;
    return g_str_is_ascii(text) ? text : NULL;
}

static void receive_health(WebKitUserContentManager *manager, WebKitJavascriptResult *result,
                           WebKitWebView *view) {
    (void)manager;
    Monitor *m = monitor_for(view);
    if (!current(m))
        return;
    char text[257];
    if (health_string(webkit_javascript_result_get_js_value(result), text) &&
        health_message(m->health, seconds(), text))
        copy_diagnostics(m);
    refresh_banner(m);
}

static void ping_done(GObject *view, GAsyncResult *result, gpointer data) {
    g_autofree uint64_t *epoch = data;
    g_autoptr(JSCValue) value = webkit_web_view_evaluate_javascript_finish(WEBKIT_WEB_VIEW(view), result, NULL);
    Monitor *m = monitor_for(view);
    if (!m || m->epoch != *epoch)
        return;
    char text[257];
    health_reply(m->health, *epoch, seconds(), current(m) ? health_string(value, text) : NULL);
    refresh_banner(m);
}

static gboolean tick(gpointer data) {
    Monitor *m = data;
    GdkWindow *window = gtk_widget_get_window(GTK_WIDGET(m->window));
    gboolean active = current(m) && window && gtk_widget_get_mapped(GTK_WIDGET(m->view)) &&
        gtk_window_has_toplevel_focus(m->window) && !gtk_grab_get_current() &&
        !(gdk_window_get_state(window) & (GDK_WINDOW_STATE_ICONIFIED | GDK_WINDOW_STATE_WITHDRAWN));
    const char *script = health_tick(m->health, seconds(), active);
    if (script) {
        uint64_t *epoch = g_new(uint64_t, 1);
        *epoch = m->epoch;
        webkit_web_view_evaluate_javascript(m->view, script, -1, "SaturnHealth", NULL, NULL, ping_done, epoch);
    }
    refresh_banner(m);
    return G_SOURCE_CONTINUE;
}

static void terminated(WebKitWebView *view, WebKitWebProcessTerminationReason reason, gpointer data) {
    (void)reason;
    (void)data;
    Monitor *m = monitor_for(view);
    if (m && m->epoch && !m->navigating) {
        m->dead = TRUE;
        health_terminated(m->health, seconds());
        refresh_banner(m);
    }
}

static void confirm_reload(Monitor *m) {
    GtkWidget *dialog = gtk_message_dialog_new(m->window, GTK_DIALOG_MODAL | GTK_DIALOG_DESTROY_WITH_PARENT,
        GTK_MESSAGE_WARNING, GTK_BUTTONS_NONE, "Reload Saturn? Unsaved drafts may be lost.");
    gtk_window_set_title(GTK_WINDOW(dialog), "Reload Saturn?");
    gtk_dialog_add_buttons(GTK_DIALOG(dialog), "Cancel", GTK_RESPONSE_CANCEL, "Reload", GTK_RESPONSE_ACCEPT, NULL);
    gtk_dialog_set_default_response(GTK_DIALOG(dialog), GTK_RESPONSE_CANCEL);
    g_autoptr(WebKitWebView) view = g_object_ref(m->view);
    uint64_t epoch = m->epoch;
    int response = gtk_dialog_run(GTK_DIALOG(dialog));
    gtk_widget_destroy(dialog);
    m = monitor_for(view);
    if (response == GTK_RESPONSE_ACCEPT && m && m->epoch == epoch)
        webkit_web_view_reload(view);
}

static void stop_monitor(GtkWidget *view, gpointer data) {
    Monitor *m = data;
    g_source_remove(m->timer);
    g_signal_handlers_disconnect_by_data(m->window, m);
    g_object_set_data(G_OBJECT(m->window), "view", NULL);
    g_object_set_data(G_OBJECT(view), "monitor", NULL);
    health_free(m->health);
    g_free(m);
}

static void monitor_view(GtkWidget *view, GtkWidget *window) {
    GtkWidget *box = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);
    gtk_container_add(GTK_CONTAINER(window), box);
    g_object_set_data(G_OBJECT(window), "view", view);
    Monitor *m = g_new0(Monitor, 1);
    m->health = health_new(profile);
    m->window = GTK_WINDOW(window);
    m->view = WEBKIT_WEB_VIEW(view);
    m->banner = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 8);
    GtkWidget *copy = gtk_button_new_with_label("Copy diagnostics");
    m->copy = GTK_BUTTON(copy);
    gtk_widget_set_size_request(copy, 160, -1);
    gtk_widget_set_focus_on_click(copy, FALSE);
    GtkWidget *reload = gtk_button_new_with_label("Reload…");
    gtk_container_add(GTK_CONTAINER(m->banner), copy);
    gtk_container_add(GTK_CONTAINER(m->banner), reload);
    gtk_container_add(GTK_CONTAINER(m->banner), gtk_label_new("Saturn may have stopped responding."));
    gtk_widget_show_all(m->banner);
    gtk_widget_hide(m->banner);
    gtk_widget_set_no_show_all(m->banner, TRUE);
    gtk_box_pack_start(GTK_BOX(box), m->banner, FALSE, FALSE, 0);
    gtk_box_pack_start(GTK_BOX(box), view, TRUE, TRUE, 0);
    g_object_set_data(G_OBJECT(view), "monitor", m);
    g_signal_connect_swapped(copy, "clicked", G_CALLBACK(copy_diagnostics), m);
    g_signal_connect_swapped(reload, "clicked", G_CALLBACK(confirm_reload), m);
    g_signal_connect_swapped(window, "notify::has-toplevel-focus", G_CALLBACK(tick), m);
    g_signal_connect_swapped(window, "grab-notify", G_CALLBACK(tick), m);
    g_signal_connect_swapped(window, "map", G_CALLBACK(tick), m);
    g_signal_connect_swapped(window, "unmap", G_CALLBACK(tick), m);
    g_signal_connect(view, "web-process-terminated", G_CALLBACK(terminated), NULL);
    g_signal_connect(view, "destroy", G_CALLBACK(stop_monitor), m);
    m->timer = g_timeout_add_seconds(1, tick, m);
    WebKitUserContentManager *manager = webkit_web_view_get_user_content_manager(m->view);
    g_autofree char *origin = g_strndup(root, strlen(root) - 1);
    g_autofree char *source = health_script(origin);
    if (!source || !m->health)
        return;
    g_signal_connect_object(manager, "script-message-received::saturnHealth", G_CALLBACK(receive_health), view, 0);
    webkit_user_content_manager_register_script_message_handler_in_world(manager, "saturnHealth", "SaturnHealth");
    WebKitUserScript *script = webkit_user_script_new_for_world(source, WEBKIT_USER_CONTENT_INJECT_TOP_FRAME,
        WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_START, "SaturnHealth", NULL, NULL);
    webkit_user_content_manager_add_script(manager, script);
    webkit_user_script_unref(script);
}

static void keymap_changed(WebKitUserContentManager *manager, WebKitJavascriptResult *result,
                           WebKitWebView *view) {
    (void)manager;
    const char *uri = webkit_web_view_get_uri(view);
    if (!canvas_page(uri))
        return;
    JSCValue *message = webkit_javascript_result_get_js_value(result);
    g_autoptr(JSCValue) capture = jsc_value_object_get_property_at_index(message, 0);
    g_autoptr(JSCValue) typing = jsc_value_object_get_property_at_index(message, 1);
    g_object_set_data(G_OBJECT(view), "capture", GINT_TO_POINTER(jsc_value_to_boolean(capture)));
    g_object_set_data(G_OBJECT(view), "typing", GINT_TO_POINTER(jsc_value_to_boolean(typing)));
    if (jsc_value_object_has_property(message, "2")) {
        new_window = shortcut(message, 2, GDK_KEY_t);
        close_window = shortcut(message, 4, GDK_KEY_w);
        zoom_in = shortcut(message, 6, GDK_KEY_plus);
        zoom_out = shortcut(message, 8, GDK_KEY_minus);
        reset_zoom = shortcut(message, 10, GDK_KEY_0);
    }
}

// Some WebKitGTK releases deliver a trusted paste with no types or files for
// a screenshot. Only the isolated top-frame observer can consume a recent
// Ctrl+V, and only for the same clipboard selection. Never decode images here.
static guint clipboard_generation;

typedef struct {
    guint generation;
    gint64 deadline;
} PasteKey;

typedef struct {
    guint generation;
    JSCContext *context;
    WebKitScriptMessageReply *reply;
} PasteRequest;

static void clipboard_changed(GtkClipboard *clipboard, GdkEventOwnerChange *event, gpointer data) {
    (void)clipboard;
    (void)event;
    (void)data;
    clipboard_generation++;
}

static void finish_paste(PasteRequest *request) {
    webkit_script_message_reply_unref(request->reply);
    g_object_unref(request->context);
    g_free(request);
}

static void png_received(GtkClipboard *clipboard, GtkSelectionData *selection, gpointer data) {
    (void)clipboard;
    PasteRequest *request = data;
    gint length = gtk_selection_data_get_length(selection);
    const guchar *bytes = gtk_selection_data_get_data(selection);
    if (request->generation == clipboard_generation && length >= 8 &&
        !memcmp(bytes, "\x89PNG\r\n\x1a\n", 8)) {
        if (length > 10 * 1024 * 1024) {
            webkit_script_message_reply_return_error_message(request->reply, "Image exceeds 10 MB");
        } else {
            // WebKit's message reply serializer doesn't preserve ArrayBuffers.
            g_autofree char *encoded = g_base64_encode(bytes, length);
            g_autoptr(JSCValue) value = jsc_value_new_string(request->context, encoded);
            webkit_script_message_reply_return_value(request->reply, value);
        }
    }
    finish_paste(request);
}

static void paste_targets(GtkClipboard *clipboard, GdkAtom *targets, gint count, gpointer data) {
    PasteRequest *request = data;
    // GTK may insert text even when the DOM event exposes no clipboard types.
    if (request->generation == clipboard_generation && count > 0 && !gtk_targets_include_text(targets, count)) {
        GdkAtom png = gdk_atom_intern_static_string("image/png");
        for (gint i = 0; i < count; i++) {
            if (targets[i] == png) {
                gtk_clipboard_request_contents(clipboard, png, png_received, request);
                return;
            }
        }
    }
    finish_paste(request);
}

static gboolean paste_png(WebKitUserContentManager *manager, JSCValue *message,
                          WebKitScriptMessageReply *reply, WebKitWebView *view) {
    (void)manager;
    PasteKey *key = g_object_get_data(G_OBJECT(view), "paste-key");
    if (!key || key->deadline < g_get_monotonic_time() || key->generation != clipboard_generation ||
        !canvas_page(webkit_web_view_get_uri(view)) || !gtk_widget_has_focus(GTK_WIDGET(view)))
        return TRUE;
    key->deadline = 0;
    PasteRequest *request = g_new(PasteRequest, 1);
    request->generation = clipboard_generation;
    request->context = g_object_ref(jsc_value_get_context(message));
    request->reply = webkit_script_message_reply_ref(reply);
    gtk_clipboard_request_targets(gtk_clipboard_get(GDK_SELECTION_CLIPBOARD), paste_targets, request);
    return TRUE;
}

static void watch_canvas(WebKitWebView *view) {
    g_autofree char *source = g_strdup_printf(
        "if (location.origin + '/' === '%s' && /^[/](c[/][A-Za-z0-9_-]{1,64}[/]?)?$/.test(location.pathname)) {"
        "  const html = document.documentElement;"
        "  const chord = b => [b?.key ?? null, b?.ctrl | b?.alt << 1 | b?.shift << 2];"
        "  function sync(update) {"
        "    const el = document.activeElement;"
        "    const state = [html.hasAttribute('data-saturn-key-capture'),"
        "      !!(el?.isContentEditable || el?.matches('input, textarea, select, iframe'))];"
        "    if (update) {"
        "      let map;"
        "      try { map = JSON.parse(html.dataset.saturnKeymap); } catch {}"
        "      state.push(...chord(map?.NewWindow), ...chord(map?.CloseWindow),"
        "        ...chord(map?.ZoomIn), ...chord(map?.ZoomOut), ...chord(map?.ResetZoom));"
        "    }"
        "    webkit.messageHandlers.keymap.postMessage(state);"
        "  }"
        "  new MutationObserver(records => sync(records.some(r => r.attributeName === 'data-saturn-keymap')))"
        "    .observe(html, {attributeFilter:['data-saturn-keymap','data-saturn-key-capture']});"
        "  for (const type of ['focusin','focusout']) document.addEventListener(type, () => sync(false), true);"
        "  sync(html.hasAttribute('data-saturn-keymap'));"
        // Bind the gesture to the production textarea and session-revision:draft key.
        "  const composer = el => document.hasFocus() && document.activeElement === el &&"
        "    el.matches('textarea#production-composer-text[data-composer-owner]:enabled:not([readonly])') &&"
        "    !html.hasAttribute('data-saturn-key-capture');"
        "  let gesture;"
        "  window.addEventListener('keydown', event => {"
        "    const el = event.target;"
        "    gesture = event.isTrusted && event.ctrlKey && event.key.toLowerCase() === 'v' && composer(el)"
        "      ? {el, owner:el.dataset.composerOwner, href:location.href} : null;"
        "  }, true);"
        // Bubble after the switch shield and ordinary file/text paste handlers.
        "  window.addEventListener('paste', async event => {"
        "    if (!event.isTrusted || !gesture) return;"
        "    const {el, owner, href} = gesture, data = event.clipboardData;"
        "    gesture = null;"
        "    const eligible = () => location.href === href && composer(el) && el.dataset.composerOwner === owner;"
        "    if (event.target !== el || event.defaultPrevented || !eligible() || !data || data.files.length ||"
        "        data.items.length || data.types.length) return;"
        "    let stale = false;"
        "    const cancel = () => { stale = true; };"
        "    const changes = new MutationObserver(cancel);"
        "    changes.observe(el, {attributeFilter:['data-composer-owner','readonly','disabled']});"
        "    el.addEventListener('blur', cancel);"
        "    window.addEventListener('pagehide', cancel);"
        "    window.addEventListener('blur', cancel);"
        // GTK would replace selected draft text with an empty string for an
        // image. Don't cancel paste itself: GTK can still insert plain text.
        "    const protect = e => {"
        "      if (e.inputType === 'insertFromPaste' && !e.data && !e.dataTransfer) e.preventDefault();"
        "    };"
        "    el.addEventListener('beforeinput', protect, {once:true});"
        "    try {"
        "      const png = await webkit.messageHandlers.pastePNG.postMessage(null);"
        "      if (!png || stale || !eligible()) return;"
        "      const files = new DataTransfer();"
        "      const raw = atob(png), bytes = new Uint8Array(raw.length);"
        "      for (let i = 0; i < raw.length; ++i) bytes[i] = raw.charCodeAt(i);"
        "      files.items.add(new File([bytes], 'image.png', {type:'image/png'}));"
        "      el.dispatchEvent(new ClipboardEvent('paste', {clipboardData:files, bubbles:true, cancelable:true}));"
        "    } catch (error) {"
        "      if (!stale && eligible()) {"
        "        el.setCustomValidity('Cannot paste image. Attach a PNG up to 10 MB.');"
        "        el.reportValidity(); el.setCustomValidity('');"
        "      }"
        "    } finally {"
        "      changes.disconnect();"
        "      window.removeEventListener('blur', cancel);"
        "      window.removeEventListener('pagehide', cancel);"
        "      el.removeEventListener('blur', cancel);"
        "      el.removeEventListener('beforeinput', protect);"
        "    }"
        "  });"
        "}", root);
    WebKitUserContentManager *manager = webkit_web_view_get_user_content_manager(view);
    g_signal_connect_object(manager, "script-message-with-reply-received::pastePNG", G_CALLBACK(paste_png), view, 0);
    webkit_user_content_manager_register_script_message_handler_with_reply(manager, "pastePNG", "Saturn");
    g_signal_connect_object(manager, "script-message-received::keymap", G_CALLBACK(keymap_changed), view, 0);
    webkit_user_content_manager_register_script_message_handler_in_world(manager, "keymap", "Saturn");
    WebKitUserScript *script = webkit_user_script_new_for_world(source, WEBKIT_USER_CONTENT_INJECT_TOP_FRAME,
        WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_END, "Saturn", NULL, NULL);
    webkit_user_content_manager_add_script(manager, script);
    webkit_user_script_unref(script);
}

// The profile owns page zoom. Consume input before WebKit dispatches to any frame.
static char *zoom_path;
static int zoom = 100;

static void adjust_zoom(int direction) {
    int next = direction ? CLAMP(zoom + direction * 10, 50, 300) : 100;
    if (next == zoom)
        return;
    zoom = next;
    for (GList *w = gtk_application_get_windows(app); w; w = w->next) {
        GtkWidget *child = g_object_get_data(G_OBJECT(w->data), "view");
        if (WEBKIT_IS_WEB_VIEW(child) && canvas_page(webkit_web_view_get_uri(WEBKIT_WEB_VIEW(child))))
            webkit_web_view_set_zoom_level(WEBKIT_WEB_VIEW(child), zoom / 100.0);
    }
    g_autofree char *text = g_strdup_printf("%d", zoom);
    if (!g_file_set_contents(zoom_path, text, -1, NULL))
        g_warning("Cannot save page zoom");
}

static gboolean scroll(WebKitWebView *view, GdkEventScroll *event, gpointer data) {
    (void)data;
    if (!(event->state & GDK_CONTROL_MASK) || !canvas_page(webkit_web_view_get_uri(view)))
        return FALSE;
    if (event->direction == GDK_SCROLL_UP || event->direction == GDK_SCROLL_DOWN) {
        adjust_zoom(event->direction == GDK_SCROLL_UP ? 1 : -1);
    } else if (event->direction == GDK_SCROLL_SMOOTH) {
        // Accumulate fractional touchpad deltas rather than stepping every event.
        static double delta;
        static guint32 last;
        if (event->time - last > 250 || delta * event->delta_y < 0 || event->is_stop)
            delta = 0;
        last = event->time;
        delta += event->delta_y;
        if (delta >= 1 || delta <= -1) {
            adjust_zoom(delta < 0 ? 1 : -1);
            delta = 0;
        }
    }
    return TRUE;
}

static gboolean zoom_in_matches(guint value, guint mask) {
    if (value == zoom_in.key && mask == zoom_in.modifiers)
        return TRUE;
    return zoom_in.key == GDK_KEY_plus && zoom_in.modifiers == GDK_CONTROL_MASK &&
        ((value == GDK_KEY_equal && mask == GDK_CONTROL_MASK) ||
         (value == GDK_KEY_plus && mask == (GDK_CONTROL_MASK | GDK_SHIFT_MASK)));
}

static gboolean key_press(GtkWindow *window, GdkEventKey *key, WebKitWebView *view) {
    guint mask = key->state & gtk_accelerator_get_default_mod_mask();
    if (key->state & (GDK_META_MASK | GDK_SUPER_MASK | GDK_MOD4_MASK))
        mask = (mask & ~(GDK_META_MASK | GDK_SUPER_MASK | GDK_MOD4_MASK)) | GDK_CONTROL_MASK;
    const char *uri = webkit_web_view_get_uri(view);
    gboolean canvas = canvas_page(uri);
    if (canvas && g_object_get_data(G_OBJECT(view), "capture"))
        return FALSE;
    if (!(mask & (GDK_CONTROL_MASK | GDK_MOD1_MASK)) &&
        (!canvas || g_object_get_data(G_OBJECT(view), "typing")))
        return FALSE;
    guint value = key->keyval;
    if (value >= GDK_KEY_A && value <= GDK_KEY_Z)
        value = gdk_keyval_to_lower(value);
    else if (value == GDK_KEY_ISO_Left_Tab || value == GDK_KEY_KP_Tab)
        value = GDK_KEY_Tab;
    else if (value == GDK_KEY_KP_Enter)
        value = GDK_KEY_Return;
    else if (value == GDK_KEY_KP_Space)
        value = GDK_KEY_space;
    else if (value == GDK_KEY_KP_Equal)
        value = GDK_KEY_equal;
    else if (value >= GDK_KEY_KP_Multiply && value <= GDK_KEY_KP_9)
        // Keypad operators and digits follow ASCII ordering from '*' to '9'.
        value = GDK_KEY_asterisk + (value - GDK_KEY_KP_Multiply);
    if (value == new_window.key && mask == new_window.modifiers)
        open_window(root, FALSE);
    else if (value == close_window.key && mask == close_window.modifiers)
        gtk_window_close(window);
    else if (canvas && zoom_in_matches(value, mask))
        adjust_zoom(1);
    else if (canvas && value == zoom_out.key && mask == zoom_out.modifiers)
        adjust_zoom(-1);
    else if (canvas && value == reset_zoom.key && mask == reset_zoom.modifiers)
        adjust_zoom(0);
    else {
        if (canvas && value == GDK_KEY_v && mask == GDK_CONTROL_MASK) {
            PasteKey *paste = g_new(PasteKey, 1);
            paste->generation = clipboard_generation;
            paste->deadline = g_get_monotonic_time() + 2 * G_TIME_SPAN_SECOND;
            g_object_set_data_full(G_OBJECT(view), "paste-key", paste, g_free);
        }
        return FALSE;
    }
    return TRUE;
}

static void loaded(WebKitWebView *view, WebKitLoadEvent event, GtkWidget *window) {
    Monitor *m = monitor_for(view);
    if (!m)
        return;
    if (event == WEBKIT_LOAD_STARTED)
        m->navigating = TRUE;
    if (event == WEBKIT_LOAD_COMMITTED || event == WEBKIT_LOAD_FINISHED)
        m->navigating = FALSE;
    if (event == WEBKIT_LOAD_COMMITTED) {
        m->dead = FALSE;
        m->epoch = health_commit(m->health, canvas_page(webkit_web_view_get_uri(view)));
    }
    tick(m);
    // Popups that redirect to a browser or download never need a window.
    if (event == WEBKIT_LOAD_COMMITTED) {
        g_object_set_data(G_OBJECT(view), "paste-key", NULL);
        webkit_web_view_set_zoom_level(view, canvas_page(webkit_web_view_get_uri(view)) ? zoom / 100.0 : 1.0);
        if (local_path(webkit_web_view_get_uri(view), ""))
            g_object_set_data(G_OBJECT(view), "github", NULL);
        gtk_window_set_title(GTK_WINDOW(window), g_object_get_data(G_OBJECT(view), "github")
            ? "Saturn – GitHub" : "Saturn");
        gtk_application_add_window(app, GTK_WINDOW(window));
        gtk_widget_show_all(window);
        acknowledge();
    }
}

static gboolean failed(WebKitWebView *view, WebKitLoadEvent event, const char *uri,
                       GError *error, GtkWidget *window) {
    (void)event;
    (void)uri;
    (void)error;
    if (!gtk_widget_get_visible(window) && !g_object_get_data(G_OBJECT(view), "download-popup"))
        gtk_widget_destroy(window);
    return TRUE;
}

static GtkWidget *create_view(WebKitWebView *parent, WebKitNavigationAction *action, gpointer data) {
    (void)action;
    (void)data;
    if (parent && g_object_get_data(G_OBJECT(parent), "github"))
        return NULL;
    GtkWidget *window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    // A popup needs its own content manager for per-window capture state.
    g_autoptr(WebKitUserContentManager) manager = webkit_user_content_manager_new();
    GtkWidget *view = parent ? g_object_new(WEBKIT_TYPE_WEB_VIEW, "related-view", parent,
        "settings", webkit_web_view_get_settings(parent), "user-content-manager", manager, NULL)
        : webkit_web_view_new_with_user_content_manager(manager);
    if (!parent)
        webkit_settings_set_user_agent_with_application_details(
            webkit_web_view_get_settings(WEBKIT_WEB_VIEW(view)), "SaturnDesktop", "1");
    gtk_window_set_title(GTK_WINDOW(window), "Saturn");
    gtk_window_set_default_size(GTK_WINDOW(window), 1280, 820);
    monitor_view(view, window);
    watch_canvas(WEBKIT_WEB_VIEW(view));
    g_signal_connect(window, "key-press-event", G_CALLBACK(key_press), view);
    g_signal_connect(view, "decide-policy", G_CALLBACK(decide), NULL);
    g_signal_connect(view, "scroll-event", G_CALLBACK(scroll), NULL);
    g_signal_connect(view, "create", G_CALLBACK(create_view), NULL);
    g_signal_connect(view, "load-changed", G_CALLBACK(loaded), window);
    g_signal_connect(view, "load-failed", G_CALLBACK(failed), window);
    g_signal_connect_swapped(view, "close", G_CALLBACK(gtk_widget_destroy), window);
    return view;
}

static void open_window(const char *uri, gboolean github) {
    GtkWidget *view = create_view(NULL, NULL, NULL);
    if (github)
        g_object_set_data(G_OBJECT(view), "github", GINT_TO_POINTER(1));
    gtk_application_add_window(app, GTK_WINDOW(gtk_widget_get_toplevel(view)));
    webkit_web_view_load_uri(WEBKIT_WEB_VIEW(view), uri);
}

static void activate(GtkApplication *application, gpointer data) {
    const char *port = data;
    primary = TRUE;
    GtkWindow *window = gtk_application_get_active_window(application);
    if (window) {
        gtk_window_present(window);
        return;
    }
    // HTTP cookies are not port-scoped; give each Saturn instance its own jar.
    profile = g_build_filename(g_get_user_data_dir(), "saturn", port, NULL);
    if (g_mkdir_with_parents(profile, 0700) != 0 || chmod(profile, 0700) != 0)
        return;
    zoom_path = g_build_filename(profile, "zoom", NULL);
    g_autofree char *text = NULL;
    guint64 saved;
    if (g_file_get_contents(zoom_path, &text, NULL, NULL) &&
        g_ascii_string_to_unsigned(text, 10, 50, 300, &saved, NULL) && saved % 10 == 0)
        zoom = (int)saved;
    g_autofree char *jar = g_build_filename(profile, "cookies.sqlite", NULL);
    WebKitWebContext *context = webkit_web_context_get_default();
    webkit_web_context_set_sandbox_enabled(context, TRUE);
    webkit_cookie_manager_set_persistent_storage(webkit_web_context_get_cookie_manager(context),
                                                 jar, WEBKIT_COOKIE_PERSISTENT_STORAGE_SQLITE);
    g_signal_connect(context, "download-started", G_CALLBACK(download_started), app);
    g_signal_connect(gtk_clipboard_get(GDK_SELECTION_CLIPBOARD), "owner-change",
                     G_CALLBACK(clipboard_changed), NULL);
    open_window(bootstrap, FALSE);
    memset(bootstrap, 0, sizeof bootstrap);
}

int main(int argc, char **argv) {
    if (argc != 2 || strcmp(argv[1], "--window") || !fgets(bootstrap, sizeof bootstrap, stdin))
        return 1;
    char port[6];
    int start = 0, end = 0;
    if (sscanf(bootstrap, "http://localhost:%5[0-9]#operator=%n%*1024[0-9A-Za-z_-]%n",
               port, &start, &end) != 1 ||
        end - start < 32 || bootstrap[end] != '\n' || port[0] == '0' || atoi(port) > 65535)
        return 1;
    bootstrap[end] = '\0';
    if (atoi(port) == 80)
        strcpy(root, "http://localhost/");
    else
        snprintf(root, sizeof root, "http://localhost:%s/", port);
    g_set_application_name("Saturn");
    g_autofree char *id = g_strdup_printf("org.saturn.Saturn.p%s", port);
    app = gtk_application_new(id, (GApplicationFlags)0);
    g_signal_connect(app, "activate", G_CALLBACK(activate), port);
    int status = g_application_run(G_APPLICATION(app), 1, argv);
    // A remote GApplication forwards activation without invoking activate here.
    if (!status && !primary)
        acknowledge();
    g_free(profile);
    g_free(zoom_path);
    g_object_unref(app);
    return ready ? status : 1;
}
