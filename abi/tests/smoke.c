/* A C program against the installed libonii-sync (mytop-project/tracker#1041): the version, a method it answers,
 * a call with its result and an error, and handles. The abi workflow builds and runs it. */
#include <stdio.h>
#include <string.h>

#include "onii-sync.h"

static int fail(const char *what) {
    fprintf(stderr, "smoke: %s\n", what);
    return 1;
}

static int call(const char *method, const char *params, OniiSyncBuf *out) {
    return onii_sync_call(method, (const uint8_t *)params, params ? strlen(params) : 0, out);
}

static int contains(const OniiSyncBuf *buf, const char *text) {
    size_t n = strlen(text);
    for (size_t i = 0; buf->ptr && i + n <= buf->len; i++) {
        if (memcmp(buf->ptr + i, text, n) == 0) return 1;
    }
    return 0;
}

int main(void) {
    if (onii_sync_version() == 0) return fail("no version");
    if (onii_sync_has_method("session.connect") != 1) return fail("session.connect is not answered");
    if (onii_sync_has_method("no.such") != 0) return fail("an unknown method is answered");

    OniiSyncBuf out;
    if (call("sync.methods", NULL, &out) != ONII_SYNC_OK || !contains(&out, "\"store.open\"")) return fail("sync.methods");
    onii_sync_buf_free(out);

    if (call("library.title_key", "{\"title\":\"Portal\"}", &out) != ONII_SYNC_OK) return fail("library.title_key");
    onii_sync_buf_free(out);

    if (call("no.such", "{}", &out) != ONII_SYNC_ERR_UNKNOWN_METHOD || !contains(&out, "unknown_method")) return fail("the unknown method's error");
    onii_sync_buf_free(out);

    if (call("library.open", "{}", &out) != ONII_SYNC_OK || !contains(&out, "\"library\"")) return fail("library.open");
    onii_sync_buf_free(out);

    if (call("cancel.new", NULL, &out) != ONII_SYNC_OK) return fail("cancel.new");
    char params[64];
    unsigned long long handle = 0;
    if (sscanf((const char *)out.ptr, "{\"cancel\":%llu}", &handle) != 1) return fail("cancel.new's handle");
    onii_sync_buf_free(out);
    snprintf(params, sizeof params, "{\"cancel\":%llu}", handle);
    if (call("cancel.fire", params, &out) != ONII_SYNC_OK) return fail("cancel.fire");
    onii_sync_buf_free(out);
    onii_sync_release(handle);
    if (call("cancel.fire", params, &out) != ONII_SYNC_ERR_ARGUMENT) return fail("a released handle still works");
    onii_sync_buf_free(out);

    puts("libonii-sync smoke test passed");
    return 0;
}
