#!/usr/bin/env bash
# Run the cross-platform external Chromium browser matrix in the caller's desktop session.
set -euo pipefail
# macOS shells default to 256 open files, too few for the cua-spaces test binaries (see scripts/ci/tests/test_nofile_limit.py).
[ "$(ulimit -Sn)" = unlimited ] || [ "$(ulimit -Sn)" -ge 10240 ] || ulimit -Sn 10240 2>/dev/null || ulimit -Sn "$(ulimit -Hn)" 2>/dev/null || true # nofile-limit

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
RUST_ROOT="${REPO_ROOT}/libs/cua-driver/rust"
ARTIFACT_DIR="${CUA_E2E_ARTIFACT_DIR:-${REPO_ROOT}/artifacts/cua-driver/standalone-browser}"

if [[ -d "${ARTIFACT_DIR}" ]] \
    && [[ -n "$(find "${ARTIFACT_DIR}" -mindepth 1 -print -quit)" ]]; then
  echo "Standalone-browser artifact directory is not empty: ${ARTIFACT_DIR}" >&2
  echo "Use a fresh CUA_E2E_ARTIFACT_DIR so rows and videos cannot be mixed across runs." >&2
  exit 2
fi

mkdir -p "${ARTIFACT_DIR}/recordings"
export CUA_E2E_DECLARATIONS_FILE="${ARTIFACT_DIR}/cases.jsonl"
export CUA_E2E_ENVIRONMENT_FILE="${ARTIFACT_DIR}/environment.jsonl"
export CUA_E2E_BROWSER_PROVENANCE_FILE="${ARTIFACT_DIR}/browser-provenance.jsonl"
export CUA_E2E_RESULTS_FILE="${ARTIFACT_DIR}/results.jsonl"
evidence_flag=--require-video
if [[ "${CUA_E2E_VIDEO:-}" == retry ]]; then evidence_flag=--require-trajectory; fi
export CUA_E2E_RECORDINGS_ROOT="${ARTIFACT_DIR}/recordings"
export CUA_TEST_WORKSPACE_ROOT="${RUST_ROOT}"
export CUA_TEST_DRIVER_BIN="${CUA_TEST_DRIVER_BIN:-${RUST_ROOT}/target/release/cua-driver}"
export CUA_TEST_REQUIRE_EXTERNAL_BROWSERS=1
export CUA_E2E_FORBID_SKIPS=1
export CUA_TEST_DRIVER_STDERR=1
export RUST_BACKTRACE="${RUST_BACKTRACE:-1}"

HOST_OS="$(uname -s)"
CARGO_DRIVER_FEATURE_ARGS=()
if [[ "${HOST_OS}" == Linux ]]; then
  # Published Linux artifacts include the portal/libei route. Compile the
  # browser matrix with the same feature set so GNOME/KDE setup cannot be
  # misclassified from a default-feature test binary that falls back to wtype.
  CARGO_DRIVER_FEATURE_ARGS=(--features portal-input,portal-capture)
fi
if [[ "${HOST_OS}" == Linux ]] \
    && [[ "${XDG_SESSION_TYPE:-}" == wayland ]] \
    && [[ -n "${WAYLAND_DISPLAY:-}" ]]; then
  # GNOME/KDE retain DISPLAY for XWayland even in native Wayland sessions.
  # Session type and the Wayland socket are the authority; opt into the native
  # backend so those desktops cannot silently exercise X11 enumeration.
  export CUA_DRIVER_RS_ENABLE_WAYLAND=1
  export ELECTRON_OZONE_PLATFORM_HINT=wayland
fi

case "${HOST_OS}" in
  Darwin)
    SENTINEL_FIXTURE="${RUST_ROOT}/test-apps/harness-electron/CuaTestHarness.Electron.app"
    ;;
  Linux)
    SENTINEL_FIXTURE="${RUST_ROOT}/test-apps/harness-electron/CuaTestHarness.Electron"
    ;;
  MINGW*|MSYS*|CYGWIN*)
    SENTINEL_FIXTURE="${RUST_ROOT}/test-apps/harness-electron/CuaTestHarness.Electron.exe"
    ;;
  *)
    echo "Unsupported standalone-browser host: ${HOST_OS}" >&2
    exit 2
    ;;
esac

PREBUILT_DIR="${CUA_E2E_PREBUILT_DIR:-}"
if [[ -n "${PREBUILT_DIR}" ]]; then
  if [[ "${HOST_OS}" != Linux ]]; then
    echo "CUA_E2E_PREBUILT_DIR requires the Linux browser bundle" >&2
    exit 2
  fi
  PREBUILT_DIR="$(cd "${PREBUILT_DIR}" && pwd)"
  export CUA_TEST_DRIVER_BIN="${PREBUILT_DIR}/driver/cua-driver"
  export CUA_TEST_APPS_ROOT="${PREBUILT_DIR}/test-apps"
  test_dir="${RUST_ROOT}/crates/cua-driver-e2e"
  report_dir="${RUST_ROOT}/crates/cua-driver-testkit"
  test_exe="${PREBUILT_DIR}/tests/standalone_browser_behavior_test"
  report_exe="${PREBUILT_DIR}/report/cua-e2e-report"
  SENTINEL_FIXTURE="${CUA_TEST_APPS_ROOT}/harness-electron/CuaTestHarness.Electron"
  for required in "${test_exe}" "${report_exe}" "${SENTINEL_FIXTURE}" "${SENTINEL_FIXTURE}.bin"; do
    if [[ ! -x "${required}" ]]; then
      echo "Missing prebuilt executable: ${required}" >&2
      exit 1
    fi
  done
elif [[ ! -e "${SENTINEL_FIXTURE}" ]]; then
  echo "[FIXTURE] Staging the Electron foreground sentinel"
  if [[ "${HOST_OS}" == MINGW* || "${HOST_OS}" == MSYS* || "${HOST_OS}" == CYGWIN* ]]; then
    powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File \
      "${REPO_ROOT}/libs/cua-driver/tests/fixtures/apps/cross-platform/electron/build.ps1"
  else
    "${REPO_ROOT}/libs/cua-driver/tests/fixtures/apps/cross-platform/electron/build.sh"
  fi
fi
if [[ ! -e "${SENTINEL_FIXTURE}" ]]; then
  echo "Electron foreground sentinel was not staged: ${SENTINEL_FIXTURE}" >&2
  exit 1
fi

: > "${CUA_E2E_DECLARATIONS_FILE}"
: > "${CUA_E2E_ENVIRONMENT_FILE}"
: > "${CUA_E2E_BROWSER_PROVENANCE_FILE}"
: > "${CUA_E2E_RESULTS_FILE}"

SOURCE_MARKER="${REPO_ROOT}/.cua-e2e-source-sha"
if [[ -f "${SOURCE_MARKER}" ]]; then
  export CUA_E2E_SOURCE_MARKER="${CUA_E2E_SOURCE_MARKER:-${SOURCE_MARKER}}"
  if [[ -z "${CUA_E2E_SOURCE_SHA:-}" ]]; then
    export CUA_E2E_SOURCE_SHA
    CUA_E2E_SOURCE_SHA="$(tr -d '[:space:]' < "${SOURCE_MARKER}")"
  fi
fi

if [[ -z "${PREBUILT_DIR}" && "${CUA_E2E_SKIP_BUILD:-0}" != 1 ]]; then
  cargo build --release -p cua-driver \
    ${CARGO_DRIVER_FEATURE_ARGS[@]+"${CARGO_DRIVER_FEATURE_ARGS[@]}"} \
    --manifest-path "${RUST_ROOT}/Cargo.toml"
fi
if [[ ! -x "${CUA_TEST_DRIVER_BIN}" ]]; then
  echo "Driver binary not found: ${CUA_TEST_DRIVER_BIN}" >&2
  exit 1
fi

if [[ "${HOST_OS}" == Linux && "${CUA_E2E_WAYLAND_SESSION:-}" == generic ]]; then
  if [[ "${XDG_SESSION_TYPE:-}" != wayland || -z "${WAYLAND_DISPLAY:-}" || -z "${SWAYSOCK:-}" ]]; then
    echo "The generic Wayland lane requires native Wayland and an out-of-band Sway oracle" >&2
    exit 2
  fi
  tests=(standalone_browser_generic_wayland_existing_profile_refusal)
else
  tests=(
    standalone_browser_owned_permission_prompt
    standalone_browser_cdp_modal
  )
  if [[ "${HOST_OS}" == Linux ]]; then
    tests+=(
      standalone_browser_capture_bound_pixel_click_background_refusal
      standalone_browser_capture_bound_pixel_click_background_control
    )
  fi
  if [[ "${HOST_OS}" != Darwin ]]; then
    tests+=(standalone_browser_existing_profile_standard_refusal)
  fi
  tests+=(
    standalone_browser_existing_profile
    standalone_browser_remote_debugging_off
    standalone_browser_multi_tab
    standalone_browser_prepare_isolated
    standalone_browser_roundtrip
    standalone_browser_state_snapshot
    standalone_browser_same_title_tabs
    standalone_browser_window_collision
  )
  if [[ "${HOST_OS}" == Darwin ]]; then
    # macOS-only native-chrome keyboard regressions, foreground pixel
    # clicks on a window that another app covers, the background
    # web-press no-op report (#4243), the first-read page content rows
    # (#4126), background pixel clicks that land at their point on web
    # content (#5484), background pixel clicks on web popup items
    # (#7696), background pixel clicks that change the page's route
    # (#7292), background clicks and keys on web menu buttons (#7664), and
    # typing after a page field's click while the address bar had the focus.
    tests+=(
      standalone_browser_native_omnibox_select_all
      standalone_browser_background_web_click_noop
      standalone_browser_foreground_covered_pixel_click
      standalone_browser_generic_type_text_completion
      standalone_browser_web_type_text_verification
      standalone_browser_background_canvas_pixel_click
      standalone_browser_background_web_popup_pixel_click
      standalone_browser_background_route_change_click
      standalone_browser_background_web_menu_button
      standalone_browser_click_moves_typing_off_address_bar
    )
  fi
fi
# shellcheck source=lib/e2e-retry-once.sh
source "${REPO_ROOT}/scripts/ci/lib/e2e-retry-once.sh"
export CUA_E2E_PLATFORM=browsers
if [[ -n "${PREBUILT_DIR}" ]]; then
  # Match cargo test's working directory and manifest environment.
  test_cmd=(env "CARGO_MANIFEST_DIR=${test_dir}" "${test_exe}")
  report_cmd=(env "CARGO_MANIFEST_DIR=${report_dir}" "${report_exe}")
elif [[ "${HOST_OS}" == Darwin && -n "${CUA_E2E_DESKTOP:-}" ]]; then
  test_dir="${RUST_ROOT}"
  report_dir="${RUST_ROOT}"
  runner=(python3 "${SCRIPT_DIR}/lib/desktop_e2e.py" run)
  test_cmd=("${runner[@]}" test -p cua-driver-e2e --test standalone_browser_behavior_test --)
  report_cmd=("${runner[@]}" run -p cua-driver-testkit --bin cua-e2e-report --)
else
  test_dir="${RUST_ROOT}"
  report_dir="${RUST_ROOT}"
  test_cmd=(cargo test --release -p cua-driver-e2e
    ${CARGO_DRIVER_FEATURE_ARGS[@]+"${CARGO_DRIVER_FEATURE_ARGS[@]}"}
    --test standalone_browser_behavior_test --)
  report_cmd=(cargo run --release -p cua-driver-testkit --bin cua-e2e-report --)
fi

failure_count=0
next_product="${CUA_E2E_BROWSER_SHARD:-}"
for test_name in "${tests[@]}"; do
  case "${next_product}" in
    chrome) export CUA_E2E_BROWSER_PRODUCTS=chrome; next_product=edge ;;
    edge) export CUA_E2E_BROWSER_PRODUCTS=edge; next_product=chrome ;;
    "") ;;
    *) echo "Invalid browser shard: ${next_product}" >&2; exit 2 ;;
  esac
  echo "[RUN] ${test_name} (${CUA_E2E_BROWSER_PRODUCTS:-installed})"
  before="$(wc -l < "${CUA_E2E_RESULTS_FILE}")"
  test_status=0
  cua_e2e_run_case "${test_name}" "${ARTIFACT_DIR}/${test_name}.log" "${test_dir}" \
    "${test_cmd[@]}" "${test_name}" --ignored --exact --nocapture --test-threads=1 || test_status=$?
  if [[ "${test_status}" != 0 ]]; then
    failure_count=$((failure_count + 1))
  elif [[ -n "${next_product}" ]] && (( $(wc -l < "${CUA_E2E_RESULTS_FILE}") <= before )); then
    echo "No result for ${test_name} on ${CUA_E2E_BROWSER_PRODUCTS}" >&2
    failure_count=$((failure_count + 1))
  fi
done

set +e
(cd "${report_dir}" && "${report_cmd[@]}" \
  --declarations "${CUA_E2E_DECLARATIONS_FILE}" \
  --environment "${CUA_E2E_ENVIRONMENT_FILE}" \
  --results "${CUA_E2E_RESULTS_FILE}" \
  --artifact-root "${ARTIFACT_DIR}" \
  "${evidence_flag}" \
  --output "${ARTIFACT_DIR}/summary.md")
report_status=$?
set -e
if [[ "${report_status}" != 0 ]]; then
  failure_count=$((failure_count + 1))
fi

if [[ "${failure_count}" != 0 ]]; then
  echo "Standalone-browser E2E had ${failure_count} failing step(s)" >&2
  exit 1
fi

echo "Standalone-browser E2E completed"
