/* SPDX-License-Identifier: MIT */
#define _DEFAULT_SOURCE
#include "cua_driver_abi.h"

#include <fcntl.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static bool contains(CuaDriverBuffer buffer, const char *needle);

typedef struct CompletionState {
  atomic_int done;
  atomic_int status;
  const char *expected;
} CompletionState;

static void complete(void *context, CuaDriverStatus status,
                     CuaDriverBuffer result, CuaDriverBuffer error) {
  CompletionState *state = (CompletionState *)context;
  if (state->expected != NULL && !contains(result, state->expected)) {
    status = CUA_DRIVER_STATUS_INTERNAL;
  }
  cua_driver_buffer_free_v1(&result);
  cua_driver_buffer_free_v1(&error);
  atomic_store(&state->status, (int)status);
  atomic_store(&state->done, 1);
}

static int fail(const char *message, CuaDriverBuffer *error) {
  if (error != NULL && error->data != NULL) {
    fprintf(stderr, "%s: %.*s\n", message, (int)error->len,
            (const char *)error->data);
    cua_driver_buffer_free_v1(error);
  } else {
    fprintf(stderr, "%s\n", message);
  }
  return 1;
}

static bool contains(CuaDriverBuffer buffer, const char *needle) {
  size_t needle_len = strlen(needle);
  if (needle_len > buffer.len) {
    return false;
  }
  for (size_t offset = 0; offset + needle_len <= buffer.len; ++offset) {
    if (memcmp(buffer.data + offset, needle, needle_len) == 0) {
      return true;
    }
  }
  return false;
}

static bool wait_for_completion(CompletionState *completion) {
  for (int attempt = 0; attempt < 2000 && !atomic_load(&completion->done);
       ++attempt) {
    usleep(1000);
  }
  return atomic_load(&completion->done) != 0;
}

int main(void) {
  CuaDriverAbiVersion version = {0};
  if (cua_driver_abi_version_v1(&version) != CUA_DRIVER_STATUS_OK ||
      version.struct_size != sizeof(CuaDriverAbiVersion) ||
      version.major != CUA_DRIVER_ABI_MAJOR ||
      !cua_driver_abi_is_compatible_v1(1, 1) ||
      !cua_driver_abi_is_compatible_v1(1, 2) ||
      !cua_driver_abi_is_compatible_v1(1, 3) ||
      !cua_driver_abi_is_compatible_v1(CUA_DRIVER_ABI_MAJOR,
                                       CUA_DRIVER_ABI_MINOR)) {
    return fail("ABI version negotiation failed", NULL);
  }

  CuaDriverHandle *driver = NULL;
  CuaDriverBuffer error = {0};
  const char *damaged = "{\"policy\":null}";
  if (cua_driver_create_v1((const uint8_t *)damaged, strlen(damaged),
                           &driver, &error) != CUA_DRIVER_STATUS_INVALID_ARGUMENT ||
      driver != NULL) {
    return fail("damaged policy created a driver", &error);
  }
  cua_driver_buffer_free_v1(&error);
  // Exercise the callbacks on macOS without inspecting the host desktop.
  // All reviewed tools remain discoverable. A missing UI must fail closed.
#ifdef __APPLE__
  const char *config = "{\"policy\":\"{\\\"rules\\\":[{\\\"tool\\\":\\\"*\\\","
                       "\\\"decision\\\":\\\"ask\\\"}]}\"}";
#else
  const char *config = NULL;
#endif
  if (cua_driver_create_v1((const uint8_t *)config, config ? strlen(config) : 0,
                           &driver, &error) != CUA_DRIVER_STATUS_OK ||
      driver == NULL) {
    return fail("driver creation failed", &error);
  }

  bool available = false;
  if (cua_driver_is_available_v1(driver, &available, &error) !=
          CUA_DRIVER_STATUS_OK ||
      !available) {
    return fail("new driver is unavailable", &error);
  }

  CuaDriverBuffer metadata = {0};
  if (cua_driver_metadata_json_v1(driver, &metadata, &error) !=
          CUA_DRIVER_STATUS_OK ||
      metadata.len == 0 ||
      !contains(metadata, "\"embedded\":true")) {
    return fail("metadata contract failed", &error);
  }
  cua_driver_buffer_free_v1(&metadata);
  cua_driver_buffer_free_v1(&metadata);

  CuaDriverBuffer tools = {0};
  if (cua_driver_list_tools_json_v1(driver, &tools, &error) !=
          CUA_DRIVER_STATUS_OK ||
      tools.len == 0 ||
      !contains(tools, "get_desktop_state") ||
      !contains(tools, "active_context") || !contains(tools, "screen_lock") ||
      !contains(tools, "browser_window_tabs") ||
      !contains(tools, "select_browser_tab") ||
      !contains(tools, "capture_filter")) {
    return fail("tool discovery contract failed", &error);
  }
  cua_driver_buffer_free_v1(&tools);

  CompletionState completion;
  completion.expected = NULL;
  atomic_init(&completion.done, 0);
  atomic_init(&completion.status, CUA_DRIVER_STATUS_INTERNAL);
  CuaDriverOperation *operation = NULL;
  const char *missing_tool = "c_abi_smoke_missing_tool";
  const char *empty_arguments = "{}";
  if (cua_driver_invoke_v1(
          driver, (const uint8_t *)missing_tool, strlen(missing_tool),
          (const uint8_t *)empty_arguments, strlen(empty_arguments), complete,
          &completion, &operation, &error) != CUA_DRIVER_STATUS_OK ||
      operation == NULL || !wait_for_completion(&completion) ||
      atomic_load(&completion.status) != CUA_DRIVER_STATUS_OK) {
    return fail("async invocation failed", &error);
  }
  cua_driver_operation_release_v1(&operation);

  atomic_store(&completion.done, 0);
  completion.expected = config ? "authorization_required" : "\"default_apps\"";
  if (cua_driver_default_apps_v1(driver, complete, &completion, &operation,
                                 &error) != CUA_DRIVER_STATUS_OK ||
      operation == NULL || !wait_for_completion(&completion) ||
      atomic_load(&completion.status) != CUA_DRIVER_STATUS_OK) {
    return fail("default apps callback failed", &error);
  }
  cua_driver_operation_release_v1(&operation);
  atomic_store(&completion.done, 0);
  completion.expected = config ? "authorization_required" : "frontmost_window_id";
  if (cua_driver_active_context_v1(driver, complete, &completion, &operation,
                                   &error) != CUA_DRIVER_STATUS_OK ||
      operation == NULL || !wait_for_completion(&completion) ||
      atomic_load(&completion.status) != CUA_DRIVER_STATUS_OK) {
    return fail("active context callback failed", &error);
  }
  cua_driver_operation_release_v1(&operation);
  atomic_store(&completion.done, 0);
  completion.expected = config ? "authorization_required" : "screen_locked";
  if (cua_driver_screen_lock_v1(driver, (const uint8_t *)empty_arguments,
                                strlen(empty_arguments), complete, &completion,
                                &operation, &error) != CUA_DRIVER_STATUS_OK ||
      operation == NULL || !wait_for_completion(&completion) ||
      atomic_load(&completion.status) != CUA_DRIVER_STATUS_OK) {
    return fail("lock status callback failed", &error);
  }
  cua_driver_operation_release_v1(&operation);

  const char *bound_options =
      "{\"public_session\":\"abi-smoke\",\"policy\":\"{\\\"rules\\\":[]}\"}";
  CuaDriverSessionHandle *session = NULL;
  if (cua_driver_session_create_v1(driver, (const uint8_t *)bound_options,
                                   strlen(bound_options), &session, &error) !=
          CUA_DRIVER_STATUS_OK || !session) {
    return fail("trusted session creation failed", &error);
  }
  atomic_store(&completion.done, 0);
  completion.expected = "permission_denied";
  const char *tool = "health_report";
  if (cua_driver_session_invoke_v1(
          session, (const uint8_t *)tool, strlen(tool),
          (const uint8_t *)empty_arguments, strlen(empty_arguments), complete,
          &completion, &operation, &error) != CUA_DRIVER_STATUS_OK ||
      !operation || !wait_for_completion(&completion) ||
      atomic_load(&completion.status) != CUA_DRIVER_STATUS_OK) {
    return fail("trusted session ignored deny-all policy", &error);
  }
  cua_driver_operation_release_v1(&operation);
  cua_driver_session_destroy_v1(&session);
  if (session != NULL) return fail("trusted session retained", NULL);

  // A missing filter must never be converted into an unrestricted screenshot.
  atomic_store(&completion.done, 0);
  if (cua_driver_capture_filtered_v1(driver, (const uint8_t *)empty_arguments,
                                     strlen(empty_arguments), complete, &completion,
                                     &operation, &error) != CUA_DRIVER_STATUS_INVALID_ARGUMENT ||
      operation != NULL || atomic_load(&completion.done)) {
    return fail("missing capture filter accepted", &error);
  }
  cua_driver_buffer_free_v1(&error);

  // Remove a live policy before dispatch. The real ABI callback must carry
  // the same structured denial for pixels and input, even without a display.
  // Keep the required .json suffix without relying on mkstemps or /tmp.
  char path[64];
  snprintf(path, sizeof(path), "cua-abi-%lu.json", (unsigned long)getpid());
  const char policy[] = "{\"rules\":[{\"tool\":\"*\",\"decision\":\"allow\"}],"
                        "\"excluded_apps\":{\"password_managers\":true}}";
  int fd = open(path, O_CREAT | O_EXCL | O_WRONLY, 0600);
  if (fd < 0) {
    return fail("create temporary policy", NULL);
  }
  bool written = write(fd, policy, sizeof(policy) - 1) == sizeof(policy) - 1;
  close(fd);
  char options[128];
  int len = snprintf(options, sizeof(options), "{\"policy_file\":\"%s\"}", path);
  CuaDriverHandle *guarded = NULL;
  CuaDriverStatus created = cua_driver_create_v1(
      (const uint8_t *)options, (size_t)len, &guarded, &error);
  if (unlink(path) != 0 || !written || created != CUA_DRIVER_STATUS_OK || !guarded) {
    return fail("configured runtime creation failed", &error);
  }
  const char *filtered = "{\"capture_filter\":{\"exclude_pids\":[1]}}";
  completion.expected = "exclusion_policy_unavailable";
  if (cua_driver_capture_filtered_v1(guarded, (const uint8_t *)filtered,
                                     strlen(filtered), complete, &completion,
                                     &operation, &error) != CUA_DRIVER_STATUS_OK ||
      operation == NULL || !wait_for_completion(&completion) ||
      atomic_load(&completion.status) != CUA_DRIVER_STATUS_OK) {
    return fail("capture did not return structured policy refusal", &error);
  }
  cua_driver_operation_release_v1(&operation);
  atomic_store(&completion.done, 0);
  const char *tabs = "{\"pid\":1,\"window_id\":1}";
  if (cua_driver_browser_window_tabs_v1(
          guarded, (const uint8_t *)tabs, strlen(tabs), complete, &completion,
          &operation, &error) != CUA_DRIVER_STATUS_OK ||
      operation == NULL || !wait_for_completion(&completion) ||
      atomic_load(&completion.status) != CUA_DRIVER_STATUS_OK) {
    return fail("tab read did not return structured policy refusal", &error);
  }
  cua_driver_operation_release_v1(&operation);
  atomic_store(&completion.done, 0);
  const char *select_tab = "{\"pid\":1,\"window_id\":1,\"tab_ref\":\"tab\"}";
  if (cua_driver_select_browser_tab_v1(
          guarded, (const uint8_t *)select_tab, strlen(select_tab), complete,
          &completion, &operation, &error) != CUA_DRIVER_STATUS_OK ||
      operation == NULL || !wait_for_completion(&completion) ||
      atomic_load(&completion.status) != CUA_DRIVER_STATUS_OK) {
    return fail("tab selection did not return structured policy refusal", &error);
  }
  cua_driver_operation_release_v1(&operation);
  atomic_store(&completion.done, 0);
  if (cua_driver_invoke_v1(guarded, (const uint8_t *)"click", 5,
                           (const uint8_t *)empty_arguments, strlen(empty_arguments),
                           complete, &completion, &operation, &error) != CUA_DRIVER_STATUS_OK ||
      operation == NULL || !wait_for_completion(&completion) ||
      atomic_load(&completion.status) != CUA_DRIVER_STATUS_OK) {
    return fail("input did not return structured policy refusal", &error);
  }
  cua_driver_operation_release_v1(&operation);
  cua_driver_destroy_v1(&guarded);

  completion.expected = NULL;
  atomic_store(&completion.done, 0);
  atomic_store(&completion.status, CUA_DRIVER_STATUS_INTERNAL);
  if (cua_driver_shutdown_v1(driver, complete, &completion, &operation,
                             &error) != CUA_DRIVER_STATUS_OK ||
      operation == NULL) {
    return fail("async shutdown submission failed", &error);
  }
  if (!wait_for_completion(&completion) ||
      atomic_load(&completion.status) != CUA_DRIVER_STATUS_OK) {
    return fail("async shutdown completion failed", NULL);
  }
  cua_driver_operation_release_v1(&operation);
  cua_driver_operation_release_v1(&operation);

  available = true;
  if (cua_driver_is_available_v1(driver, &available, &error) !=
          CUA_DRIVER_STATUS_OK ||
      available) {
    return fail("shutdown driver remained available", &error);
  }

  cua_driver_destroy_v1(&driver);
  cua_driver_destroy_v1(&driver);
  if (driver != NULL) {
    return fail("driver destruction did not clear the handle", NULL);
  }
  return 0;
}
