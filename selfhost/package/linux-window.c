#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <webkit2/webkit2.h>

static GtkApplication *app;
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
        } else if (ready && g_str_has_prefix(uri, root) && !strcmp(uri + strlen(root), "mcp-setup")) {
            const char *source = webkit_web_view_get_uri(view);
            if (source && g_str_has_prefix(source, root) && webkit_navigation_action_is_user_gesture(action)) {
                g_autofree char *setup = g_strconcat(root, "#mcp-setup", NULL);
                open_external(setup);
            }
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

static gboolean key_press(GtkWindow *window, GdkEventKey *key, gpointer data) {
    (void)data;
    if ((key->state & gtk_accelerator_get_default_mod_mask()) != GDK_CONTROL_MASK)
        return FALSE;
    switch (gdk_keyval_to_lower(key->keyval)) {
    case GDK_KEY_t:
        open_window(root, FALSE);
        return TRUE;
    case GDK_KEY_w:
        gtk_window_close(window);
        return TRUE;
    default:
        return FALSE;
    }
}

static void loaded(WebKitWebView *view, WebKitLoadEvent event, GtkWidget *window) {
    // Popups that redirect to a browser or download never need a window.
    if (event == WEBKIT_LOAD_COMMITTED) {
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
    GtkWidget *view = parent ? webkit_web_view_new_with_related_view(parent) : webkit_web_view_new();
    if (!parent)
        webkit_settings_set_user_agent_with_application_details(
            webkit_web_view_get_settings(WEBKIT_WEB_VIEW(view)), "SaturnDesktop", "1");
    gtk_window_set_title(GTK_WINDOW(window), "Saturn");
    gtk_window_set_default_size(GTK_WINDOW(window), 1280, 820);
    gtk_container_add(GTK_CONTAINER(window), view);
    g_signal_connect(window, "key-press-event", G_CALLBACK(key_press), NULL);
    g_signal_connect(view, "decide-policy", G_CALLBACK(decide), NULL);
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
    g_autofree char *profile = g_build_filename(g_get_user_data_dir(), "saturn", port, NULL);
    if (g_mkdir_with_parents(profile, 0700) != 0 || chmod(profile, 0700) != 0)
        return;
    g_autofree char *jar = g_build_filename(profile, "cookies.sqlite", NULL);
    WebKitWebContext *context = webkit_web_context_get_default();
    webkit_web_context_set_sandbox_enabled(context, TRUE);
    webkit_cookie_manager_set_persistent_storage(webkit_web_context_get_cookie_manager(context),
                                                 jar, WEBKIT_COOKIE_PERSISTENT_STORAGE_SQLITE);
    g_signal_connect(context, "download-started", G_CALLBACK(download_started), app);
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
    g_object_unref(app);
    return ready ? status : 1;
}
