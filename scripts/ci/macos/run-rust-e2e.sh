#!/usr/bin/env bash
# Run the canonical Rust desktop matrix in a logged-in macOS user session.
# macOS harness tests use the installed, TCC-authorized cua-driver daemon path.
# The install must embed CUA_DRIVER_SOURCE_SHA; the Lume wrapper owns that step.
set -euo pipefail
# macOS shells default to 256 open files, too few for the cua-spaces test binaries (see scripts/ci/tests/test_nofile_limit.py).
[ "$(ulimit -Sn)" = unlimited ] || [ "$(ulimit -Sn)" -ge 10240 ] || ulimit -Sn 10240 2>/dev/null || ulimit -Sn "$(ulimit -Hn)" 2>/dev/null || true # nofile-limit

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." && pwd)"
DRIVER_ROOT="${REPO_ROOT}/libs/cua-driver"
RUST_ROOT="${DRIVER_ROOT}/rust"
SUITE="${CUA_E2E_INTERNAL_LANE:-all}"
BUILD_FIXTURES=1
test_runner=(cargo)
if [[ -n "${CUA_E2E_DESKTOP:-}" ]]; then
  test_runner=(python3 "${REPO_ROOT}/scripts/ci/lib/desktop_e2e.py" run)
fi

usage() {
  cat <<'EOF'
Usage: run-rust-e2e.sh [--no-build]

Run from a logged-in macOS desktop after install-local and TCC authorization.
The testkit proxies MCP calls through the installed CuaDriver daemon.
The installed daemon must embed the same CUA_DRIVER_SOURCE_SHA as this source.
Because this is a disposable behavior-test desktop, that daemon must have been
started with --permission-mode unrestricted --dangerously-bypass-approvals.
Maintainers should use libs/cua-driver/tests/runners/macos-lume/run-all.sh.
The contributor-facing command always runs the complete matrix.
EOF
}

# Capture a command's full output before matching it. Piping a producer into
# `grep -q` closes its stdout mid-write, the driver CLI can panic on that broken
# pipe, and `pipefail` then reports the panic as the pipeline's status even when
# the pattern matched.
CAPTURED_OUTPUT=""
capture_command_output() {
  local status=0
  CAPTURED_OUTPUT=""
  CAPTURED_OUTPUT="$("$@" 2>&1)" || status=$?
  return "${status}"
}

output_contains() {
  local needle="$1"
  shift
  local status=0
  capture_command_output "$@" || status=$?
  if ((status != 0)); then
    return 1
  fi
  [[ "${CAPTURED_OUTPUT}" == *"${needle}"* ]]
}

json_string_array() {
  local item
  local result=''
  for item in "$@"; do
    result="${result:+${result},}$(jq -n --arg value "${item}" '$value')"
  done
  printf '[%s]\n' "${result}"
}

# The Lume runner points CARGO_TARGET_DIR at an absolute, per-invocation
# namespace instead of the inherited rust/target directory. Refuse relative
# values because this script invokes Cargo from more than one working directory.
resolved_build_target_dir() {
  local configured="${CARGO_TARGET_DIR:-}"
  if [[ -z "${configured}" ]]; then
    printf '%s/target\n' "${RUST_ROOT}"
    return 0
  fi
  case "${configured}" in
    /*) printf '%s\n' "${configured}" ;;
    *)
      echo "CARGO_TARGET_DIR must be absolute for macOS E2E: ${configured}" >&2
      return 2
      ;;
  esac
}

FAILURE_COUNT=0
FAILED_LANES=()
VIDEO_FAILURES=()
PREFLIGHT_FAILED=0
REPORT_FAILED=0

note_lane_failure() {
  FAILURE_COUNT=$((FAILURE_COUNT + 1))
  FAILED_LANES+=("$1")
}

note_video_failure() {
  FAILURE_COUNT=$((FAILURE_COUNT + 1))
  VIDEO_FAILURES+=("$1")
}

json_bool() {
  if [[ "$1" == 1 ]]; then
    printf 'true\n'
  else
    printf 'false\n'
  fi
}

# One machine-readable record of what failed, so a caller can tell a single
# typed cell failure apart from a lane, video, preflight, or report failure.
write_failure_record() {
  local failures_file="$1"
  jq -n \
    --arg schema 'cua-driver/e2e-failures@v1' \
    --arg suite "${SUITE}" \
    --arg cell_filter "${CUA_E2E_CELL_FILTER:-}" \
    --arg harness_filter "${CUA_E2E_HARNESS_FILTER:-}" \
    --argjson failure_count "${FAILURE_COUNT}" \
    --argjson preflight_failed "$(json_bool "${PREFLIGHT_FAILED}")" \
    --argjson report_failed "$(json_bool "${REPORT_FAILED}")" \
    --argjson lanes "$(json_string_array ${FAILED_LANES[@]+"${FAILED_LANES[@]}"})" \
    --argjson video_failures "$(json_string_array ${VIDEO_FAILURES[@]+"${VIDEO_FAILURES[@]}"})" \
    '{schema: $schema, suite: $suite,
      filters: {cell: $cell_filter, harness: $harness_filter},
      failure_count: $failure_count, preflight_failed: $preflight_failed,
      report_failed: $report_failed, lanes: $lanes,
      video_failures: $video_failures}' \
    > "${failures_file}"
}

# shellcheck source=../lib/e2e-retry-once.sh
source "${REPO_ROOT}/scripts/ci/lib/e2e-retry-once.sh"
export CUA_E2E_PLATFORM=macos

run_test() {
  local name="$1"; shift
  local log_name="${name//[^a-zA-Z0-9._-]/_}"
  echo "[RUN] ${name}"
  local exit_code=0
  cua_e2e_run_case "${name}" "${ARTIFACT_DIR}/${log_name}.log" "${RUST_ROOT}" "$@" || exit_code=$?
  if [[ "${exit_code}" != 0 ]]; then
    note_lane_failure "${name}"
  fi
}

filter_contains_exact() {
  local filter="$1"
  local expected="$2"
  local value
  [[ -z "${filter}" ]] && return 0
  while IFS= read -r value; do
    value="${value#"${value%%[![:space:]]*}"}"
    value="${value%"${value##*[![:space:]]}"}"
    [[ "${value}" == "${expected}" ]] && return 0
  done < <(tr ',' '\n' <<< "${filter}")
  return 1
}

# The full shared lane certifies at least SHARED_MIN_CELLS_PER_HOST cells for
# each macOS shared harness host (120 for the unfiltered run). A sharded
# certification run names its hosts in CUA_E2E_HARNESS_FILTER and keeps the
# same per-host floor, so the shards together still certify 120 cells. Every
# token must name a known shared host: a typo must not shrink the gate.
MACOS_SHARED_HOSTS=(electron tauri wkwebview)
SHARED_MIN_CELLS_PER_HOST=40
shared_min_cells_for_harness_filter() {
  local filter="$1"
  local token known host
  local -a selected=()
  if [[ -z "${filter//[[:space:],]/}" ]]; then
    if [[ -n "${filter}" ]]; then
      echo "CUA_E2E_HARNESS_FILTER names no harness host: '${filter}'" >&2
      return 1
    fi
    printf '%s\n' "$((SHARED_MIN_CELLS_PER_HOST * ${#MACOS_SHARED_HOSTS[@]}))"
    return 0
  fi
  while IFS= read -r token; do
    token="${token#"${token%%[![:space:]]*}"}"
    token="${token%"${token##*[![:space:]]}"}"
    if [[ -z "${token}" ]]; then
      echo "CUA_E2E_HARNESS_FILTER has an empty host name: '${filter}'" >&2
      return 1
    fi
    known=0
    for host in "${MACOS_SHARED_HOSTS[@]}"; do
      [[ "${token}" == "${host}" ]] && known=1
    done
    if ((known == 0)); then
      echo "CUA_E2E_HARNESS_FILTER names an unknown macOS shared host: '${token}'" \
        "(known: ${MACOS_SHARED_HOSTS[*]})" >&2
      return 1
    fi
    for host in ${selected[@]+"${selected[@]}"}; do
      [[ "${token}" == "${host}" ]] && continue 2
    done
    selected+=("${token}")
  done < <(tr ',' '\n' <<< "${filter}")
  printf '%s\n' "$((SHARED_MIN_CELLS_PER_HOST * ${#selected[@]}))"
}

native_retry_filter_active() {
  [[ -n "${CUA_E2E_CELL_FILTER:-}" || -n "${CUA_E2E_HARNESS_FILTER:-}" ]]
}

# scripts/ci/macos/appkit-cells.tsv maps each AppKit cell id to the exact Rust
# test that owns it. The full native lane and a single-cell selection both read it.
run_appkit_cells() {
  local cell test_name
  while IFS=$'\t' read -r cell test_name; do
    if filter_contains_exact "${CUA_E2E_HARNESS_FILTER:-}" appkit \
        && filter_contains_exact "${CUA_E2E_CELL_FILTER:-}" "${cell}"; then
      NATIVE_FILTER_MATCHES=$((NATIVE_FILTER_MATCHES + 1))
      run_test "appkit-${test_name}" "${test_runner[@]}" test -p cua-driver-e2e --test harness_appkit_test -- \
        --ignored --exact "${test_name}" --nocapture --test-threads=1
    fi
  done < "${SCRIPT_DIR}/appkit-cells.tsv"
}

native_swiftui_test_selected() {
  local cell="$1"
  filter_contains_exact "${CUA_E2E_HARNESS_FILTER:-}" swiftui \
    && filter_contains_exact "${CUA_E2E_CELL_FILTER:-}" "${cell}"
}

if [[ "${CUA_E2E_RUNNER_LIB_ONLY:-0}" == 1 ]]; then
  # Sourced by the focused runner tests, which exercise the helpers above
  # without a live macOS desktop.
  if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
    echo "CUA_E2E_RUNNER_LIB_ONLY is valid only when this script is sourced" >&2
    exit 2
  fi
  return 0
fi

while (($#)); do
  case "$1" in
    --no-build) BUILD_FIXTURES=0 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
  shift
done

case "$SUITE" in
  shared|native|capture|all) ;;
  *) echo "unsupported internal lane: $SUITE" >&2; exit 2 ;;
esac

SOURCE_MARKER="${CUA_E2E_SOURCE_MARKER:-${REPO_ROOT}/.cua-e2e-source-sha}"
if git -C "${REPO_ROOT}" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  if [[ -n "$(git -C "${REPO_ROOT}" status --porcelain --untracked-files=normal)" ]]; then
    echo "macOS canonical E2E requires a clean working tree" >&2
    exit 2
  fi
  RESOLVED_SOURCE_SHA="$(git -C "${REPO_ROOT}" rev-parse HEAD)"
elif [[ -f "${SOURCE_MARKER}" ]]; then
  RESOLVED_SOURCE_SHA="$(tr -d '[:space:]' < "${SOURCE_MARKER}")"
  export CUA_E2E_SOURCE_MARKER="${SOURCE_MARKER}"
else
  echo "macOS canonical E2E requires git metadata or ${SOURCE_MARKER}" >&2
  exit 2
fi
if [[ -z "${CUA_E2E_SOURCE_SHA:-}" ]]; then
  CUA_E2E_SOURCE_SHA="${RESOLVED_SOURCE_SHA}"
fi
if [[ ! "${CUA_E2E_SOURCE_SHA}" =~ ^[0-9a-fA-F]{40}$ ]]; then
  echo "CUA_E2E_SOURCE_SHA must be a full 40-character commit SHA" >&2
  exit 2
fi
EXPECTED_SOURCE_SHA_LOWER="$(printf '%s' "${CUA_E2E_SOURCE_SHA}" | tr '[:upper:]' '[:lower:]')"
RESOLVED_SOURCE_SHA_LOWER="$(printf '%s' "${RESOLVED_SOURCE_SHA}" | tr '[:upper:]' '[:lower:]')"
if [[ "${EXPECTED_SOURCE_SHA_LOWER}" != "${RESOLVED_SOURCE_SHA_LOWER}" ]]; then
  echo "macOS E2E source ${RESOLVED_SOURCE_SHA} does not match requested SHA ${CUA_E2E_SOURCE_SHA}" >&2
  exit 2
fi
export CUA_E2E_SOURCE_SHA
export CUA_DRIVER_SOURCE_SHA="${CUA_E2E_SOURCE_SHA}"

ARTIFACT_DIR="${REPO_ROOT}/artifacts/cua-driver/macos"
RECORDING_ROOT="${ARTIFACT_DIR}/recordings"
if [[ -e "${RECORDING_ROOT}" ]]; then
  RECORDING_ARCHIVE="$(mktemp -d "${TMPDIR:-/tmp}/cua-macos-e2e-recordings.XXXXXX")"
  mv "${RECORDING_ROOT}" "${RECORDING_ARCHIVE}/recordings"
  echo "Previous recordings preserved at ${RECORDING_ARCHIVE}/recordings"
fi
mkdir -p "${RECORDING_ROOT}"
RESULTS_FILE="${ARTIFACT_DIR}/results.jsonl"
DECLARATIONS_FILE="${ARTIFACT_DIR}/cases.jsonl"
ENVIRONMENT_FILE="${ARTIFACT_DIR}/environment.jsonl"
SUMMARY_FILE="${ARTIFACT_DIR}/summary.md"
FAILURES_FILE="${ARTIFACT_DIR}/failures.json"
mkdir -p "${ARTIFACT_DIR}"
: > "${DECLARATIONS_FILE}"
: > "${ENVIRONMENT_FILE}"
: > "${RESULTS_FILE}"
rm -f "${SUMMARY_FILE}"
# A record from a previous attempt must never describe this one.
rm -f "${FAILURES_FILE}"

export CUA_E2E_DECLARATIONS_FILE="${DECLARATIONS_FILE}"
export CUA_E2E_ENVIRONMENT_FILE="${ENVIRONMENT_FILE}"
export CUA_E2E_RESULTS_FILE="${RESULTS_FILE}"
evidence_flag=--require-video
if [[ "${CUA_E2E_VIDEO:-}" == retry ]]; then evidence_flag=--require-trajectory; fi
export CUA_E2E_RECORDINGS_ROOT="${RECORDING_ROOT}"
export CUA_TEST_WORKSPACE_ROOT="${RUST_ROOT}"
BUILD_TARGET_DIR="$(resolved_build_target_dir)"
export CUA_TEST_DRIVER_BIN="${BUILD_TARGET_DIR}/release/cua-driver"
export CUA_TEST_APPS_ROOT="${RUST_ROOT}/test-apps"
export CUA_TEST_REQUIRE_FIXTURES=1
export CUA_TEST_DRIVER_STDERR=1
export CUA_E2E_FORBID_SKIPS=1
unset CUA_E2E_EXPECTED_MIN_CELLS
if [[ ("${SUITE}" == shared || "${SUITE}" == all) && -z "${CUA_E2E_CELL_FILTER:-}" ]]; then
  if ! CUA_E2E_EXPECTED_MIN_CELLS="$(shared_min_cells_for_harness_filter "${CUA_E2E_HARNESS_FILTER:-}")"; then
    exit 2
  fi
  export CUA_E2E_EXPECTED_MIN_CELLS
fi

command -v ffmpeg >/dev/null || { echo "ffmpeg is required for E2E trajectory videos" >&2; exit 1; }
command -v ffprobe >/dev/null || { echo "ffprobe is required for E2E trajectory validation" >&2; exit 1; }
command -v jq >/dev/null || { echo "jq is required for E2E ownership validation" >&2; exit 1; }

fixture_args=()
if [[ -n "${CUA_E2E_DESKTOP:-}" ]] && {
  [[ "${SUITE}" != shared && "${SUITE}" != all ]] ||
    ! filter_contains_exact "${CUA_E2E_HARNESS_FILTER:-}" tauri
}; then
  fixture_args=(--skip tauri)
fi
if [[ "${BUILD_FIXTURES}" == 1 ]]; then
  if [[ "${CUA_E2E_SKIP_BUILD:-0}" != 1 ]]; then
    cargo build --release -p cua-driver --manifest-path "${RUST_ROOT}/Cargo.toml"
  fi
  bash "${DRIVER_ROOT}/tests/fixtures/build/macos.sh" ${fixture_args[@]+"${fixture_args[@]}"}
fi

if [[ ! -x "${CUA_TEST_DRIVER_BIN}" ]]; then
  echo "Required driver binary was not built: ${CUA_TEST_DRIVER_BIN}" >&2
  exit 1
fi
MACOS_DAEMON_SOCKET="${CUA_E2E_MACOS_DAEMON_SOCKET:-${HOME}/Library/Caches/cua-driver/cua-driver.sock}"
MACOS_DAEMON_BIN="${CUA_E2E_INSTALLED_DRIVER_BIN:-${CUA_TEST_DRIVER_BIN}}"
if ! output_contains "permission mode: unrestricted" \
    "${MACOS_DAEMON_BIN}" status --socket "${MACOS_DAEMON_SOCKET}"; then
  printf '%s\n' "${CAPTURED_OUTPUT}" >&2
  echo "macOS canonical E2E requires an explicitly unrestricted disposable worker daemon" >&2
  echo "Use tests/runners/macos-lume/run-all.sh, which restores standard mode afterward" >&2
  exit 1
fi

required_fixtures=()
required_fixtures+=("${CUA_TEST_APPS_ROOT}/harness-electron/CuaTestHarness.Electron.app")
if [[ "${SUITE}" == shared || "${SUITE}" == all ]]; then
  if [[ ${#fixture_args[@]} == 0 ]]; then
    required_fixtures+=("${CUA_TEST_APPS_ROOT}/harness-tauri/CuaTestHarness.Tauri.app")
  fi
  required_fixtures+=("${CUA_TEST_APPS_ROOT}/harness-wkwebview/CuaTestHarness.WKWebView.app")
fi
if [[ "${SUITE}" == native || "${SUITE}" == all ]]; then
  required_fixtures+=(
    "${CUA_TEST_APPS_ROOT}/harness-appkit/CuaTestHarness.AppKit.app"
    "${CUA_TEST_APPS_ROOT}/harness-swiftui/CuaTestHarness.SwiftUI.app"
  )
fi
for fixture in "${required_fixtures[@]}"; do
  [[ -d "${fixture}" ]] || { echo "Required fixture missing: ${fixture}" >&2; exit 1; }
done

run_report() {
  (cd "${RUST_ROOT}" && "${test_runner[@]}" run -p cua-driver-testkit --bin cua-e2e-report -- \
    --declarations "${DECLARATIONS_FILE}" \
    --environment "${ENVIRONMENT_FILE}" \
    --results "${RESULTS_FILE}" \
    --artifact-root "${ARTIFACT_DIR}" \
    "${evidence_flag}" \
    --output "${SUMMARY_FILE}")
}

echo "[PREFLIGHT] macOS daemon identity, fixture, AX, capture, and video"
set +e
(cd "${RUST_ROOT}" && "${test_runner[@]}" test -p cua-driver-e2e --test e2e_environment_preflight_test -- \
  --ignored --exact canonical_e2e_environment_is_ready --nocapture --test-threads=1) \
  2>&1 | tee "${ARTIFACT_DIR}/environment-preflight.log"
PREFLIGHT_EXIT=${PIPESTATUS[0]}
set -e
if [[ "${PREFLIGHT_EXIT}" != 0 ]]; then
  PREFLIGHT_FAILED=1
  FAILURE_COUNT=$((FAILURE_COUNT + 1))
  set +e
  run_report
  set -e
  write_failure_record "${FAILURES_FILE}"
  echo "macOS E2E environment preflight failed" >&2
  exit 1
fi

if [[ "${SUITE}" == shared || "${SUITE}" == all ]]; then
  run_test protected-permission-prompt-socket "${test_runner[@]}" test -p cua-driver \
    --test permission_prompt_authorization_test -- --test-threads=1
  run_test protected-host-self-launch "${test_runner[@]}" test -p platform-macos \
    --lib os::launch::tests -- --test-threads=1
  run_test sdk-runtime-contract "${test_runner[@]}" test -p cua-driver-sdk --lib -- --test-threads=1
  run_test sdk-runtime-configuration "${test_runner[@]}" test -p cua-driver-sdk \
    --test runtime_configuration -- --test-threads=1
  run_test private-worker-lifecycle "${test_runner[@]}" test -p cua-driver \
    --test private_worker_test -- --test-threads=1
  # macOS private workers host the agent-cursor overlay window, so these rows
  # are ignored under plain `cargo test` and run only on this desktop.
  run_test private-worker-overlay "${test_runner[@]}" test -p cua-driver \
    --test private_worker_test -- --ignored --exact \
    private_worker_owns_one_runtime_without_a_reconnect_endpoint \
    dropping_the_host_closes_and_terminates_the_private_worker \
    private_worker_owns_the_macos_cursor_overlay_facility --test-threads=1
  run_test shared-app-matrix "${test_runner[@]}" test -p cua-driver-e2e --test cross_platform_behavior_test -- \
    --ignored --exact shared_web_action_matrix_is_state_verified \
    --nocapture --test-threads=1
  run_test embedded-browser-routes "${test_runner[@]}" test -p cua-driver-e2e --test cross_platform_behavior_test -- \
    --ignored --exact embedded_browser_routes_are_exact_or_refused \
    --nocapture --test-threads=1
  run_test webkit-background-paste "${test_runner[@]}" test -p cua-driver-e2e --test cross_platform_behavior_test -- \
    --ignored --exact webkit_background_paste_runs_the_edit_menu_item \
    --nocapture --test-threads=1
  run_test web-set-value-numeric-text "${test_runner[@]}" test -p cua-driver-e2e --test cross_platform_behavior_test -- \
    --ignored --exact web_set_value_keeps_numeric_text_exact \
    --nocapture --test-threads=1
  run_test chromium-date-segments "${test_runner[@]}" test -p cua-driver-e2e --test cross_platform_behavior_test -- \
    --ignored --exact chromium_date_segments_take_focus_and_typed_text \
    --nocapture --test-threads=1
fi
if [[ "${SUITE}" == native || "${SUITE}" == all ]]; then
  NATIVE_FILTER_MATCHES=0
  if ! native_retry_filter_active; then
    run_test agent-cursor-showcase "${test_runner[@]}" test -p cua-driver-e2e \
      --test agent_cursor_showcase_test -- \
      --ignored --nocapture --test-threads=1
  fi
  run_appkit_cells

  while IFS='|' read -r swiftui_cell swiftui_test; do
    if native_swiftui_test_selected "${swiftui_cell}"; then
      NATIVE_FILTER_MATCHES=$((NATIVE_FILTER_MATCHES + 1))
      run_test "swiftui-${swiftui_test}" "${test_runner[@]}" test -p cua-driver-e2e --test harness_swiftui_test -- \
        --ignored --exact "${swiftui_test}" --nocapture --test-threads=1
    fi
  done <<'EOF'
macos-swiftui-ax-tree-ax-not-applicable|harness_swiftui_smoke
macos-swiftui-left-click-ax-background|harness_swiftui_counter_background
macos-swiftui-set-value-ax-background|harness_swiftui_set_value_background
macos-swiftui-popover-open-ax-foreground|harness_swiftui_popover_foreground
macos-swiftui-menu-open-ax-background|harness_swiftui_menu_button_background
macos-swiftui-menu-open-after-user-input-ax-background|harness_swiftui_menu_button_waits_for_the_user_to_go_idle
macos-swiftui-menu-open-while-typing-ax-background|harness_swiftui_menu_button_never_rises_while_the_user_types
macos-swiftui-form-toggle-label-ax-not-applicable|harness_swiftui_form_toggle_label
EOF

  if native_retry_filter_active; then
    if ((NATIVE_FILTER_MATCHES == 0)); then
      echo "No native test owns the requested harness/cell filter" >&2
      note_lane_failure native-filter-selection
    fi
  else
    run_test installed-app-launch "${test_runner[@]}" test -p cua-driver-e2e --test installed_app_launch_macos_test -- \
      --ignored --nocapture --test-threads=1
    run_test installed-app-textedit "${test_runner[@]}" test -p cua-driver-e2e --test installed_app_textedit_macos_test -- \
      --ignored --exact background_type_on_native_cocoa_is_ax_verified \
      --nocapture --test-threads=1
    run_test installed-app-textedit-undo-redo "${test_runner[@]}" test -p cua-driver-e2e --test installed_app_textedit_macos_test -- \
      --ignored --exact background_undo_and_redo_follow_the_textedit_menu_item \
      --nocapture --test-threads=1
    run_test installed-app-textedit-hotkey "${test_runner[@]}" test -p cua-driver-e2e --test installed_app_textedit_macos_test -- \
      --ignored --exact foreground_window_hotkey_selects_all_behind_another_app \
      --nocapture --test-threads=1
    run_test installed-app-textedit-hotkey-sibling "${test_runner[@]}" test -p cua-driver-e2e --test installed_app_textedit_macos_test -- \
      --ignored --exact foreground_window_hotkey_reaches_an_unfocused_sibling_of_the_frontmost_app \
      --nocapture --test-threads=1
    run_test installed-app-textedit-type-text-sibling "${test_runner[@]}" test -p cua-driver-e2e --test installed_app_textedit_macos_test -- \
      --ignored --exact foreground_window_type_text_never_lands_in_the_focused_sibling \
      --nocapture --test-threads=1
    run_test installed-app-calculator env -u CUA_E2E_RECORDINGS_ROOT \
      "${test_runner[@]}" test -p cua-driver-e2e --test installed_app_calculator_macos_test -- \
      --ignored --nocapture --test-threads=1
    run_test installed-app-screen-sharing "${test_runner[@]}" test -p cua-driver-e2e --test screen_sharing_macos_test -- \
      --ignored --exact foreground_type_text_reaches_a_minimized_screen_sharing_window \
      --nocapture --test-threads=1
    # These rows assert through System Events and CoreGraphics oracles rather
    # than typed matrix results, so they must not leave unowned trajectories.
    run_test bring-to-front env -u CUA_E2E_RECORDINGS_ROOT \
      "${test_runner[@]}" test -p cua-driver-e2e --test bring_to_front_macos_test -- \
      --ignored --nocapture --test-threads=1
    run_test frontmost-app env -u CUA_E2E_RECORDINGS_ROOT \
      "${test_runner[@]}" test -p cua-driver-e2e --test frontmost_app_macos_test -- \
      --ignored --nocapture --test-threads=1
    # Tk derives click locations from the hardware pointer. The rows skip with
    # an explicit reason when python3 lacks tkinter (hosted images may not ship
    # it); set CUA_TEST_REQUIRE_TK=1 where Tk is provisioned.
    run_test tk-pointer-click env -u CUA_E2E_RECORDINGS_ROOT \
      "${test_runner[@]}" test -p cua-driver-e2e --test tk_pointer_click_macos_test -- \
      --ignored --nocapture --test-threads=1
    run_test java-awt-click env -u CUA_E2E_RECORDINGS_ROOT \
      "${test_runner[@]}" test -p cua-driver-e2e --test java_awt_click_macos_test -- \
      --ignored --nocapture --test-threads=1
    run_test tk-pointer-toolkit-detect "${test_runner[@]}" test -p platform-macos --lib \
      input::pointer_toolkit::tests:: -- --ignored --nocapture --test-threads=1
  fi
fi
if [[ "${SUITE}" == capture || "${SUITE}" == all ]]; then
  run_test capture-contract "${test_runner[@]}" test -p cua-driver-e2e --test capture_contract_test -- \
    --ignored --nocapture --test-threads=1
  run_test capture-environment env CUA_TEST_DRIVER_BIN="${MACOS_DAEMON_BIN}" \
    "${test_runner[@]}" test -p cua-driver-e2e --test macos_capture_environment_test -- \
    --ignored --nocapture --test-threads=1
  run_test desktop-scope "${test_runner[@]}" test -p cua-driver-e2e --test desktop_scope_macos_test -- \
    --ignored --nocapture --test-threads=1
  run_test observer-native-snapshot "${test_runner[@]}" test -p cua-driver-testkit --lib \
    observer::macos::tests:: -- --ignored --nocapture --test-threads=1
  # Runs a dedicated instance of the installed app with an isolated extension
  # home, so the shared daemon never gains the developer-only E2E extension or
  # the published cua-perception release. The published-catalog row downloads
  # the pinned release assets and needs python3 with tkinter.
  run_test perception-capture-loop "${test_runner[@]}" test -p cua-driver-e2e \
    --test perception_capture_loop_test -- \
    --ignored --nocapture --test-threads=1
fi

video_count=0
while IFS= read -r -d '' video; do
  video_count=$((video_count + 1))
  if ! ffprobe -v error -show_entries format=duration \
      -of default=noprint_wrappers=1:nokey=1 "${video}" >/dev/null; then
    echo "[VIDEO FAIL] Unplayable trajectory: ${video}" >&2
    note_video_failure "unplayable:${video#"${ARTIFACT_DIR}/"}"
  fi
done < <(find "${RECORDING_ROOT}" -type f -name recording.mp4 -print0)

OWNED_VIDEOS="$(mktemp)"
jq -r 'select(.evidence.video != null) | .evidence.video' "${RESULTS_FILE}" > "${OWNED_VIDEOS}"
while IFS= read -r -d '' video; do
  relative="${video#"${ARTIFACT_DIR}/"}"
  if [[ "${relative}" == recordings/environment-preflight-*/recording.mp4 ]]; then
    continue
  fi
  if ! grep -Fxq -- "${relative}" "${OWNED_VIDEOS}"; then
    echo "[VIDEO FAIL] Orphan trajectory has no typed result row: ${relative}" >&2
    note_video_failure "orphan:${relative}"
  fi
done < <(find "${RECORDING_ROOT}" -type f -name recording.mp4 -print0)
rm -f "${OWNED_VIDEOS}"

while IFS= read -r -d '' error_file; do
  echo "[VIDEO FAIL] ${error_file}" >&2
  cat "${error_file}" >&2
  note_video_failure "recording-error:${error_file#"${ARTIFACT_DIR}/"}"
done < <(find "${RECORDING_ROOT}" -type f -name recording-error.txt -print0)

if [[ "${video_count}" == 0 ]]; then
  echo "[VIDEO FAIL] No E2E trajectory videos were produced" >&2
  note_video_failure "no-trajectories"
fi

set +e
run_report
REPORT_EXIT=$?
set -e
if [[ "${REPORT_EXIT}" != 0 ]]; then
  echo "macOS E2E result validation failed" >&2
  REPORT_FAILED=1
  FAILURE_COUNT=$((FAILURE_COUNT + 1))
fi

write_failure_record "${FAILURES_FILE}"

if [[ "${FAILURE_COUNT}" != 0 ]]; then
  echo "macOS Rust E2E suite had ${FAILURE_COUNT} failure signal(s)" >&2
  exit 1
fi
echo "macOS Rust E2E suite completed: ${SUITE}"
