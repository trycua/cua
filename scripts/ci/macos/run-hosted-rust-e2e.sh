#!/usr/bin/env bash
# Prepare a fresh GitHub-hosted macOS 26 runner and run one canonical E2E lane.
# The shared, native, and capture lanes partition the repo-local matrix. The
# browser lane runs the standalone Chrome/Edge matrix plus Helium when installed
# by the hosted workflow.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." && pwd)"
DRIVER_ROOT="${REPO_ROOT}/libs/cua-driver"
LOCAL_APP="/Applications/CuaDriverLocal.app"
INSTALLED_BIN="${LOCAL_APP}/Contents/MacOS/cua-driver-local"
TCC_SEEDER="${DRIVER_ROOT}/tests/runners/macos-lume/seed-tcc-guest.sh"
LANE="${CUA_E2E_INTERNAL_LANE:-}"
BOOTSTRAP_DIR="${REPO_ROOT}/artifacts/cua-driver/macos-hosted-bootstrap"
BROWSER_ARTIFACT_DIR="${REPO_ROOT}/artifacts/cua-driver/macos-standalone-browser"
# The browser lane certifies every installed product the Lume seed carries,
# or an explicit shard. Chrome and Edge are both installed on the hosted image.
BROWSER_PRODUCT="${CUA_E2E_BROWSER_PRODUCT:-}"
STANDALONE_BROWSER_PRODUCTS="chrome,edge"
# app path|code-signing identifier|vendor team, matching the driver's pid-free
# isolated-launch attestation in platform-macos/src/browser/platform.rs.
STANDALONE_BROWSER_APPS=(
  "/Applications/Google Chrome.app|com.google.Chrome|EQHXZ8M8AV"
  "/Applications/Microsoft Edge.app|com.microsoft.edgemac|UBF8T346G9"
)
# The hosted browser lane enables Helium after installing the pinned app.
if [[ "${CUA_E2E_INCLUDE_HELIUM:-0}" == 1 ]]; then
  STANDALONE_BROWSER_PRODUCTS+=",helium"
  STANDALONE_BROWSER_APPS+=("/Applications/Helium.app|net.imput.helium|S4Q33XPHB4")
fi
KEYCHAIN="${RUNNER_TEMP:-}/cua-driver-hosted-signing.keychain-db"
DAEMON_SOCKET="${HOME}/Library/Caches/cua-driver-local/cua-driver-local.sock"
SCREEN_CAPTURE_APPROVALS="${HOME}/Library/Group Containers/group.com.apple.replayd/ScreenCaptureApprovals.plist"
SCREEN_CAPTURE_CLIENT="com.trycua.driver.local"
KEYCHAIN_PASSWORD=""
DAEMON_STARTED=0
DAEMON_LOG="${BOOTSTRAP_DIR}/daemon-output.log"
TRUSTED_IDENTITY=""
WATCHDOG_PID=""
# `log show --start` reads local time as "YYYY-MM-DD HH:MM:SS"; an ISO-8601
# "...Z" stamp makes it fail with "Failed conversion" and write no log at all.
RUN_START="$(date +'%Y-%m-%d %H:%M:%S')"
ORIGINAL_KEYCHAINS=()

run_bounded() {
  local seconds="$1"
  shift
  /usr/bin/perl -e 'alarm shift; exec @ARGV' "${seconds}" "$@"
}

mark_phase() {
  printf '%s %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$1" \
    | tee "${BOOTSTRAP_DIR}/phase.txt"
}

# shellcheck disable=SC2329 # Invoked through the EXIT trap below.
capture_diagnostics() {
  local command_status=$?
  local cleanup_failed=0
  record_cleanup() {
    local label="$1"
    shift
    "$@"
    local cleanup_status=$?
    printf '%s=%s\n' "${label}" "${cleanup_status}" \
      >> "${BOOTSTRAP_DIR}/cleanup-status.txt"
    if [[ "${cleanup_status}" != 0 ]]; then
      cleanup_failed=1
    fi
  }
  record_cleanup_attempt() {
    local label="$1"
    shift
    "$@"
    printf '%s=%s\n' "${label}" "$?" \
      >> "${BOOTSTRAP_DIR}/cleanup-attempts.txt"
  }
  verify_system_certificate_absent() {
    local certificates
    certificates="$(security find-certificate -Z -a \
      /Library/Keychains/System.keychain 2>/dev/null || true)"
    [[ "${certificates}" != *"${TRUSTED_IDENTITY}"* ]]
  }
  verify_code_signing_trust_absent() {
    local trust_dump
    local trust_status
    trust_dump="$(run_bounded 20 sudo -n security dump-trust-settings -d 2>&1)"
    trust_status=$?
    printf '%s\n' "${trust_dump}" \
      > "${BOOTSTRAP_DIR}/cleanup-trust-settings.txt"
    if [[ "${trust_status}" != 0 \
        && "${trust_dump}" != *"No Trust Settings were found."* ]]; then
      return 1
    fi
    [[ "${trust_dump}" != *"${CUA_LOCAL_SIGN_CN}"* ]]
  }
  trap - EXIT
  set +e
  mkdir -p "${BOOTSTRAP_DIR}"
  printf '%s\n' "${command_status}" > "${BOOTSTRAP_DIR}/exit-status.txt"
  if [[ -n "${WATCHDOG_PID}" ]]; then
    kill "${WATCHDOG_PID}" >/dev/null 2>&1
    wait "${WATCHDOG_PID}" 2>/dev/null
  fi
  pgrep -lf 'cua-driver-local|tccd|WindowServer' \
    > "${BOOTSTRAP_DIR}/relevant-processes.txt" 2>&1
  launchctl print "gui/$(id -u)" > "${BOOTSTRAP_DIR}/launchd-gui.txt" 2>&1
  # Crash reports the daemon wrote during this run (newer than the phase file).
  find "${HOME}/Library/Logs/DiagnosticReports" -maxdepth 1 \
    -name 'cua-driver*' -newer "${BOOTSTRAP_DIR}/phase.txt" \
    -exec cp {} "${BOOTSTRAP_DIR}/" \; 2>/dev/null
  if [[ -x "${INSTALLED_BIN}" ]]; then
    "${INSTALLED_BIN}" status --socket "${DAEMON_SOCKET}" \
      > "${BOOTSTRAP_DIR}/daemon-status.txt" 2>&1
    "${INSTALLED_BIN}" permissions status --socket "${DAEMON_SOCKET}" --json \
      > "${BOOTSTRAP_DIR}/permissions-final.json" 2> "${BOOTSTRAP_DIR}/permissions-final.err"
    codesign -dvvv -r- "${LOCAL_APP}" \
      > "${BOOTSTRAP_DIR}/codesign-final.txt" 2>&1
    if [[ "${DAEMON_STARTED}" == 1 ]]; then
      "${INSTALLED_BIN}" stop --socket "${DAEMON_SOCKET}" >/dev/null 2>&1
    fi
  fi
  if [[ "${command_status}" == 0 ]]; then
    /usr/bin/perl -e 'alarm shift; exec @ARGV' 60 \
      /usr/bin/log show --last 15m --style compact \
      --predicate 'process == "cua-driver-local" OR process == "tccd"' \
      > "${BOOTSTRAP_DIR}/unified-log.txt" 2>&1
  else
    /usr/bin/perl -e 'alarm shift; exec @ARGV' 60 \
      /usr/bin/log show --start "${RUN_START}" --style compact \
      --predicate 'process == "cua-driver-local" OR process == "tccd"' \
      > "${BOOTSTRAP_DIR}/unified-log.txt" 2>&1
  fi
  if [[ "${TRUSTED_IDENTITY}" =~ ^[0-9A-Fa-f]{40}$ ]]; then
    # Tahoe's trust-removal helper can be terminated after removing the trust
    # row. Record that attempt, then judge cleanup from independent certificate
    # and admin Trust Settings checks after every certificate copy is gone.
    record_cleanup_attempt remove_trust run_bounded 20 \
      sudo -n security remove-trusted-cert -d "${CERTIFICATE_PEM}" \
      >/dev/null 2>&1
    record_cleanup delete_system_certificate run_bounded 20 \
      sudo -n security delete-certificate -Z "${TRUSTED_IDENTITY}" \
      /Library/Keychains/System.keychain >/dev/null 2>&1
  fi
  if ((${#ORIGINAL_KEYCHAINS[@]})); then
    record_cleanup restore_keychain_search_list run_bounded 20 \
      security list-keychains -d user -s \
      "${ORIGINAL_KEYCHAINS[@]}" >/dev/null 2>&1
  fi
  if [[ -n "${KEYCHAIN}" && -f "${KEYCHAIN}" ]]; then
    record_cleanup delete_temporary_keychain run_bounded 20 \
      security delete-keychain "${KEYCHAIN}" >/dev/null 2>&1
  fi
  if [[ "${TRUSTED_IDENTITY}" =~ ^[0-9A-Fa-f]{40}$ ]]; then
    record_cleanup verify_system_certificate_absent \
      verify_system_certificate_absent
    record_cleanup verify_code_signing_trust_absent \
      verify_code_signing_trust_absent
  fi
  if [[ "${cleanup_failed}" == 1 && "${command_status}" == 0 ]]; then
    command_status=1
  fi
  exit "${command_status}"
}
trap capture_diagnostics EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

fail() {
  echo "hosted-macos-e2e: $*" >&2
  exit 2
}

capture_command_output() {
  local output_file="$1"
  shift
  "$@" > "${output_file}" 2>&1
}

[[ "$(uname -s)" == Darwin ]] || fail "requires macOS"
[[ "${GITHUB_ACTIONS:-}" == true ]] || fail "requires GitHub Actions"
# Manual dispatch, or the stable Cua Driver tag release gate. Pull request
# events never seed hosted TCC state.
if [[ "${GITHUB_EVENT_NAME:-}" != workflow_dispatch ]]; then
  [[ ( "${GITHUB_EVENT_NAME:-}" == push && "${GITHUB_REF:-}" == refs/tags/cua-driver-rs-v* ) \
      || ( "${GITHUB_EVENT_NAME:-}" == schedule && "${GITHUB_REF:-}" == refs/heads/main ) \
      || ( "${GITHUB_EVENT_NAME:-}" == push && "${GITHUB_REF:-}" == refs/heads/main ) ]] \
    || fail "runs only from workflow_dispatch, a stable cua-driver-rs tag release gate, the nightly schedule on main, or the post-merge push to main"
fi
[[ "${RUNNER_ENVIRONMENT:-}" == github-hosted ]] \
  || fail "requires a GitHub-hosted runner"
[[ "${RUNNER_OS:-}" == macOS ]] || fail "requires RUNNER_OS=macOS"
[[ "${ImageOS:-}" == macos26 ]] || fail "requires the macos-26 runner image"
[[ -z "${SSH_CONNECTION:-}" && -z "${SSH_TTY:-}" ]] \
  || fail "SSH sessions cannot seed or certify hosted TCC state"
case "${LANE}" in
  shared|native|capture|browser) ;;
  live)
    [[ "${GITHUB_EVENT_NAME}" == workflow_dispatch ]] \
      || fail "live smoke requires a manual dispatch"
    ;;
  *) fail "CUA_E2E_INTERNAL_LANE must be shared, native, capture, browser, or live" ;;
esac
if [[ -n "${BROWSER_PRODUCT}" ]]; then
  [[ "${LANE}" == browser ]] \
    || fail "CUA_E2E_BROWSER_PRODUCT is valid only for the browser lane"
  case "${BROWSER_PRODUCT}" in
    chrome|edge)
      # Verify both vendor installations before alternating products. Each
      # product has a different first case on the two independent desktops.
      export CUA_E2E_BROWSER_SHARD="${BROWSER_PRODUCT}"
      ;;
    helium)
      [[ "${CUA_E2E_INCLUDE_HELIUM:-0}" == 1 ]] \
        || fail "CUA_E2E_BROWSER_PRODUCT=helium requires CUA_E2E_INCLUDE_HELIUM=1"
      STANDALONE_BROWSER_PRODUCTS="helium"
      STANDALONE_BROWSER_APPS=("/Applications/Helium.app|net.imput.helium|S4Q33XPHB4")
      ;;
    *)
      fail "CUA_E2E_BROWSER_PRODUCT must be chrome, edge, or helium"
      ;;
  esac
fi

CURRENT_USER="$(id -un)"
CONSOLE_USER="$(stat -f '%Su' /dev/console)"
[[ "${CURRENT_USER}" == runner && "${CONSOLE_USER}" == runner ]] \
  || fail "expected runner as current and console user; got ${CURRENT_USER}/${CONSOLE_USER}"
launchctl print "gui/$(id -u)" >/dev/null 2>&1 \
  || fail "no Aqua launchd GUI domain is available"

SIP_STATUS="$(csrutil status 2>&1 || true)"
[[ "${SIP_STATUS}" == "System Integrity Protection status: disabled." ]] \
  || fail "requires SIP disabled; got: ${SIP_STATUS}"
MODEL="$(sysctl -n hw.model 2>/dev/null || true)"
[[ "${MODEL}" == VirtualMac* ]] \
  || fail "expected an isolated VirtualMac runner; got hw.model=${MODEL:-unknown}"

for command_name in cargo codesign ffmpeg ffprobe git jq node npm openssl \
    security sqlite3 xcrun; do
  command -v "${command_name}" >/dev/null 2>&1 \
    || fail "missing hosted runner dependency: ${command_name}"
done
[[ -n "${RUNNER_TEMP:-}" && "${RUNNER_TEMP}" == /* ]] \
  || fail "RUNNER_TEMP must be an absolute path"
[[ "${CARGO_TARGET_DIR:-}" == /* ]] \
  || fail "CARGO_TARGET_DIR must be an absolute, per-job directory"
[[ ! -e "${CARGO_TARGET_DIR}" ]] \
  || fail "refusing to reuse Cargo target directory ${CARGO_TARGET_DIR}"
[[ ! -e "${LOCAL_APP}" ]] \
  || fail "refusing a runner with a pre-existing ${LOCAL_APP}"
[[ ! -e "${KEYCHAIN}" ]] \
  || fail "refusing a runner with a pre-existing signing keychain"
sudo -n -v >/dev/null 2>&1 \
  || fail "requires the hosted runner's noninteractive sudo policy"
if [[ "${LANE}" == browser ]]; then
  # A missing or unsigned vendor browser must fail the lane; it never shrinks
  # the certified product set.
  mkdir -p "${BOOTSTRAP_DIR}"
  : > "${BOOTSTRAP_DIR}/standalone-browser-finderinfo-removed.txt"
  for browser_entry in "${STANDALONE_BROWSER_APPS[@]}"; do
    IFS='|' read -r browser_app browser_identifier browser_team <<< "${browser_entry}"
    browser_executable="${browser_app}/Contents/MacOS/$(basename "${browser_app}" .app)"
    [[ -x "${browser_executable}" ]] \
      || fail "missing hosted standalone browser: ${browser_app}"
    # The hosted image provisions Edge with a stray com.apple.FinderInfo xattr
    # on a framework directory. Extended attributes are not signed content, and
    # strict verification (like the driver's own attestation) rejects that
    # Finder detritus. Remove only that attribute, record each path, and still
    # require the full strict vendor requirement below.
    # The attribute can sit on a framework symlink, so clear it from both the
    # link (-s) and its target; the strict requirement check is the judge.
    finderinfo_paths=()
    while IFS= read -r -d '' finderinfo_path; do
      finderinfo_paths+=("${finderinfo_path}")
    done < <(find "${browser_app}" -xattrname com.apple.FinderInfo -print0)
    for finderinfo_path in ${finderinfo_paths[@]+"${finderinfo_paths[@]}"}; do
      printf '%s\n' "${finderinfo_path}" \
        >> "${BOOTSTRAP_DIR}/standalone-browser-finderinfo-removed.txt"
      run_bounded 20 sudo -n /usr/bin/xattr -s -d com.apple.FinderInfo \
        "${finderinfo_path}" >/dev/null 2>&1 || true
      run_bounded 20 sudo -n /usr/bin/xattr -d com.apple.FinderInfo \
        "${finderinfo_path}" >/dev/null 2>&1 || true
    done
    browser_requirement="=anchor apple generic and certificate leaf[subject.OU] = \"${browser_team}\" and identifier \"${browser_identifier}\""
    if ! browser_verify_output="$(codesign --verify --strict -vvvv \
        --test-requirement "${browser_requirement}" "${browser_executable}" 2>&1)"; then
      printf '%s\n' "${browser_verify_output}" >&2
      codesign -dvvv "${browser_executable}" >&2 2>&1 || true
      fail "hosted standalone browser signature is not valid: ${browser_executable}"
    fi
  done
fi

SOURCE_SHA="$(git -C "${REPO_ROOT}" rev-parse HEAD)"
[[ "${CUA_E2E_SOURCE_SHA:-}" =~ ^[0-9a-fA-F]{40}$ ]] \
  || fail "CUA_E2E_SOURCE_SHA must be a full commit SHA"
EXPECTED_SHA="$(printf '%s' "${CUA_E2E_SOURCE_SHA}" | tr '[:upper:]' '[:lower:]')"
[[ "${SOURCE_SHA}" == "${EXPECTED_SHA}" ]] \
  || fail "checked out ${SOURCE_SHA}, expected ${CUA_E2E_SOURCE_SHA}"
[[ -z "$(git -C "${REPO_ROOT}" status --porcelain --untracked-files=normal)" ]] \
  || fail "requires a clean exact-SHA checkout"

mkdir -p "${BOOTSTRAP_DIR}"
{
  printf 'source_sha=%s\n' "${SOURCE_SHA}"
  printf 'lane=%s\n' "${LANE}"
  printf 'current_user=%s\n' "${CURRENT_USER}"
  printf 'console_user=%s\n' "${CONSOLE_USER}"
  printf 'model=%s\n' "${MODEL}"
  printf 'sip=%s\n' "${SIP_STATUS}"
  printf 'image_os=%s\n' "${ImageOS}"
  printf 'image_version=%s\n' "${ImageVersion:-unknown}"
  sw_vers
  rustc --version
  node --version
  xcode-select -p
  ffmpeg -version 2>&1 | sed -n '1p'
  ffprobe -version 2>&1 | sed -n '1p'
  jq --version
} > "${BOOTSTRAP_DIR}/environment.txt"
if [[ "${LANE}" == browser ]]; then
  {
    printf 'standalone_browser_products=%s\n' "${STANDALONE_BROWSER_PRODUCTS}"
    for browser_entry in "${STANDALONE_BROWSER_APPS[@]}"; do
      browser_app="${browser_entry%%|*}"
      printf '%s version=%s\n' "${browser_app}" \
        "$(defaults read "${browser_app}/Contents/Info" CFBundleShortVersionString)"
      codesign -dv "${browser_app}" 2>&1 \
        | grep -E '^(Identifier|TeamIdentifier)='
      # Informational only: the driver attests the main executable, and the
      # hosted image's Edge bundle does not pass a whole-bundle strict check.
      printf 'bundle_strict_verify: '
      codesign --verify --strict "${browser_app}" 2>&1 && printf 'ok\n'
    done
  } > "${BOOTSTRAP_DIR}/standalone-browsers.txt"
fi

cat > "${BOOTSTRAP_DIR}/cleanup-targets.txt" <<EOF
Installer recursive cleanup is limited to source-derived task-owned paths:
- ${RUNNER_TEMP}/cua-driver-local/packages/releases/0.0.0-local-release-*/Skills/cua-driver
- ${RUNNER_TEMP}/cua-driver-local/packages/releases/0.0.0-local-release-*/CuaDriverLocal.app
- /Applications/CuaDriverLocal.app.install-backup.<pid>
- /Applications/CuaDriverLocal.app only while restoring a failed fresh-runner install
- mktemp signing and csreq directories under the runner's temporary directory
EOF

export CUA_MACOS_HOSTED_PROBE_DIR="${BOOTSTRAP_DIR}/gui-probe"
mark_phase "gui-probe"
bash "${SCRIPT_DIR}/probe-hosted-runner.sh"

mkdir -p "${CARGO_TARGET_DIR}"
if [[ -n "${CUA_E2E_DESKTOP:-}" ]]; then
  python3 "${REPO_ROOT}/scripts/ci/lib/desktop_e2e.py" restore tests
fi
KEYCHAIN_PASSWORD="$(openssl rand -hex 24)"
mark_phase "signing-bootstrap"
run_bounded 30 security create-keychain -p "${KEYCHAIN_PASSWORD}" "${KEYCHAIN}"
run_bounded 30 security set-keychain-settings -lut 21600 "${KEYCHAIN}"
run_bounded 30 security unlock-keychain -p "${KEYCHAIN_PASSWORD}" "${KEYCHAIN}"
while IFS= read -r keychain_entry; do
  [[ -n "${keychain_entry}" ]] && ORIGINAL_KEYCHAINS+=("${keychain_entry}")
done < <(security list-keychains -d user \
  | sed -E 's/^[[:space:]]*"//; s/"[[:space:]]*$//')
run_bounded 30 security list-keychains -d user -s \
  "${KEYCHAIN}" "${ORIGINAL_KEYCHAINS[@]}"

export CUA_DRIVER_LOCAL_HOME="${RUNNER_TEMP}/cua-driver-local"
export CUA_DRIVER_LOCAL_INSTALL_DIR="${RUNNER_TEMP}/cua-driver-bin"
export CUA_DRIVER_LOCAL_SIGNING_KEYCHAIN="${KEYCHAIN}"
export CUA_DRIVER_SOURCE_SHA="${SOURCE_SHA}"

export OS=Darwin
export BOLD="" NORMAL="" RED="" GREEN="" BLUE="" YELLOW=""
# shellcheck disable=SC1090,SC1091
. "${DRIVER_ROOT}/scripts/_local-signing.sh"
IDENTITY="$(ensure_local_signing_identity)"
[[ "${IDENTITY}" =~ ^[0-9A-Fa-f]{40}$ ]] \
  || fail "could not create the temporary code-signing identity"
CERTIFICATE_PEM="${RUNNER_TEMP}/cua-driver-hosted-signing.pem"
security find-certificate -c "${CUA_LOCAL_SIGN_CN}" -p "${KEYCHAIN}" \
  > "${CERTIFICATE_PEM}"
TRUSTED_IDENTITY="${IDENTITY}"
run_bounded 30 sudo -n security add-trusted-cert -d -r trustRoot \
  -p codeSign -k /Library/Keychains/System.keychain "${CERTIFICATE_PEM}"
run_bounded 30 security set-key-partition-list -S apple-tool:,apple:,codesign: -s \
  -k "${KEYCHAIN_PASSWORD}" "${KEYCHAIN}" >/dev/null
security find-identity -v -p codesigning "${KEYCHAIN}" \
  | grep -Fq "${IDENTITY}" \
  || fail "temporary identity is not valid for code signing"
export CUA_DRIVER_LOCAL_SIGNING_IDENTITY="${IDENTITY}"
printf '%s\n' "${IDENTITY}" > "${BOOTSTRAP_DIR}/signing-identity-sha1.txt"

SIGNING_PROBE="${RUNNER_TEMP}/cua-driver-signing-probe"
cp /bin/echo "${SIGNING_PROBE}"
run_bounded 30 codesign --force --sign "${IDENTITY}" \
  --keychain "${KEYCHAIN}" "${SIGNING_PROBE}"
codesign --verify --strict "${SIGNING_PROBE}"
codesign -d -r- "${SIGNING_PROBE}" \
  > "${BOOTSTRAP_DIR}/signing-probe-requirement.txt" 2>&1
grep -Eq "certificate (leaf|root)" "${BOOTSTRAP_DIR}/signing-probe-requirement.txt" \
  || fail "temporary signing probe is not certificate-backed"

mark_phase "install-local"
echo "[INSTALL] Building and installing ${SOURCE_SHA} with a temporary certificate identity"
bash "${DRIVER_ROOT}/scripts/install-local.sh" \
  --release --require-stable-signing \
  2>&1 | tee "${BOOTSTRAP_DIR}/install-local.log"

capture_command_output "${BOOTSTRAP_DIR}/codesign-requirement.txt" \
  codesign -d -r- "${LOCAL_APP}"
grep -Eq "certificate (leaf|root)" "${BOOTSTRAP_DIR}/codesign-requirement.txt" \
  || fail "installed app does not have a certificate-backed designated requirement"
codesign --verify --deep --strict "${LOCAL_APP}"

# macOS 15+ separately reminds each responsible app before direct capture,
# even when Screen Recording is granted. The hosted image pre-approves its
# runner agent, but this signed app is the responsible ScreenCaptureKit client.
# The driver reads this bundle-identifier entry as recorded consent; without
# it, implicit captures refuse with direct_capture_consent_required (CUA-1792).
echo "[CAPTURE] Suppressing the app-specific private-window-picker reminder"
mark_phase "screen-capture-approval"
mkdir -p "$(dirname "${SCREEN_CAPTURE_APPROVALS}")"
defaults write "${SCREEN_CAPTURE_APPROVALS}" "${SCREEN_CAPTURE_CLIENT}" -dict \
  kScreenCaptureApprovalLastAlerted -date "3024-01-01 00:00:00 +0000" \
  kScreenCaptureApprovalLastUsed -date "3024-01-01 00:00:00 +0000"
killall -HUP replayd >/dev/null 2>&1 || true
defaults read "${SCREEN_CAPTURE_APPROVALS}" "${SCREEN_CAPTURE_CLIENT}" \
  > "${BOOTSTRAP_DIR}/screen-capture-approval.txt"
grep -Fq "kScreenCaptureApprovalLastAlerted" \
  "${BOOTSTRAP_DIR}/screen-capture-approval.txt" \
  || fail "app-specific screen capture reminder approval was not stored"
grep -Fq "kScreenCaptureApprovalLastUsed" \
  "${BOOTSTRAP_DIR}/screen-capture-approval.txt" \
  || fail "app-specific screen capture last-used approval was not stored"

echo "[TCC] Seeding only Accessibility and Screen Capture for the installed app"
mark_phase "seed-tcc"
bash "${TCC_SEEDER}" \
  --app "${LOCAL_APP}" \
  --expected-client com.trycua.driver.local \
  2>&1 | tee "${BOOTSTRAP_DIR}/seed-tcc.log"

# Supporting smoke only. Keep the ordinary matrix on the default build and
# never issue a certification artifact for the experimental command.
if [[ "${LANE}" == live ]]; then
  mark_phase "live-smoke"
  bash "${DRIVER_ROOT}/tests/fixtures/build/macos.sh" --only appkit
  python3 "${SCRIPT_DIR}/../cua-driver-live-smoke/macos.py" \
    "${LOCAL_APP}" \
    "${DRIVER_ROOT}/rust/test-apps/harness-appkit/CuaTestHarness.AppKit.app/Contents/MacOS/CuaTestHarness.AppKit" \
    2>&1 | tee "${BOOTSTRAP_DIR}/live-smoke.log"
  exit 0
fi

echo "[DAEMON] Launching the installed app with the existing-profile grant"
mark_phase "daemon-start"
# `open` drops the daemon's stdout and stderr unless told where to put them.
# They hold the reason a daemon exits or stops answering, so keep both.
: > "${DAEMON_LOG}"
open -n -g --stdout "${DAEMON_LOG}" --stderr "${DAEMON_LOG}" "${LOCAL_APP}" --args \
  serve \
  --socket "${DAEMON_SOCKET}" \
  --grant existing-profile
DAEMON_STARTED=1

PERMISSIONS_READY=0
for _ in {1..60}; do
  if "${INSTALLED_BIN}" permissions status --socket "${DAEMON_SOCKET}" --json \
      > "${BOOTSTRAP_DIR}/permissions.json" 2> "${BOOTSTRAP_DIR}/permissions.err" \
      && jq -e '
        .daemon_running == true
        and .accessibility == true
        and .screen_recording == true
        and .screen_recording_capturable == null
        and .direct_capture_status == "not_checked"
        and .source.attribution == "driver-daemon"
      ' "${BOOTSTRAP_DIR}/permissions.json" >/dev/null; then
    PERMISSIONS_READY=1
    break
  fi
  sleep 1
done
[[ "${PERMISSIONS_READY}" == 1 ]] \
  || fail "installed daemon did not report the seeded app-specific permissions"
[[ -S "${DAEMON_SOCKET}" ]] || fail "installed daemon socket is missing"

"${INSTALLED_BIN}" call --socket "${DAEMON_SOCKET}" get_config '{}' \
  > "${BOOTSTRAP_DIR}/driver-config.json"
grep -Fq "${SOURCE_SHA}" "${BOOTSTRAP_DIR}/driver-config.json" \
  || fail "installed daemon did not report the requested source SHA"
"${INSTALLED_BIN}" call --socket "${DAEMON_SOCKET}" list_apps '{}' \
  > "${BOOTSTRAP_DIR}/driver-list-apps.json"

# Record what a daemon that stopped answering is doing before it is restarted:
# a stack sample of each matching process, and its open sockets. A restart
# erases this, and without it a wedged daemon cannot be told from a crash.
capture_wedged_daemon() {
  local daemon_pid
  local seen=0
  for daemon_pid in $(pgrep -f "cua-driver-local serve --socket ${DAEMON_SOCKET}" 2>/dev/null); do
    seen=1
    printf '%s daemon pid %s still running; sampling it\n' \
      "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "${daemon_pid}"
    run_bounded 30 /usr/bin/sample "${daemon_pid}" 5 -file \
      "${BOOTSTRAP_DIR}/daemon-wedged-sample-${daemon_pid}.txt" >/dev/null 2>&1 || true
  done
  if [[ "${seen}" == 0 ]]; then
    printf '%s no daemon process is running (it exited)\n' \
      "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  fi
}

watch_daemon() {
  local daemon_status
  while sleep 3; do
    daemon_status="$("${INSTALLED_BIN}" status --socket "${DAEMON_SOCKET}" 2>&1 || true)"
    if [[ "${daemon_status}" != *"active grants: existing-profile (all, startup, no expiry)"* ]]; then
      printf '%s daemon status probe failed; confirming before restart\n' \
        "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
      printf '%s\n' "${daemon_status}"
      for _ in {1..3}; do
        sleep 1
        daemon_status="$("${INSTALLED_BIN}" status --socket "${DAEMON_SOCKET}" 2>&1 || true)"
        [[ "${daemon_status}" == *"active grants: existing-profile (all, startup, no expiry)"* ]] && break
      done
      if [[ "${daemon_status}" == *"active grants: existing-profile (all, startup, no expiry)"* ]]; then
        continue
      fi
      printf '%s daemon remained unavailable or missing its browser grant; restarting\n' \
        "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
      printf '%s\n' "${daemon_status}"
      capture_wedged_daemon
      "${INSTALLED_BIN}" stop --socket "${DAEMON_SOCKET}" >/dev/null 2>&1 || true
      open -n -g --stdout "${DAEMON_LOG}" --stderr "${DAEMON_LOG}" "${LOCAL_APP}" --args \
        serve \
        --socket "${DAEMON_SOCKET}" \
        --grant existing-profile
      for _ in {1..60}; do
        sleep 1
        daemon_status="$("${INSTALLED_BIN}" status --socket "${DAEMON_SOCKET}" 2>&1 || true)"
        [[ "${daemon_status}" == *"active grants: existing-profile (all, startup, no expiry)"* ]] && break
      done
    fi
  done
}
watch_daemon >> "${BOOTSTRAP_DIR}/daemon-watchdog.log" 2>&1 &
WATCHDOG_PID=$!

export CUA_E2E_INSTALLED_DRIVER_BIN="${INSTALLED_BIN}"
export CUA_E2E_MACOS_DAEMON_SOCKET="${DAEMON_SOCKET}"
# install-local already staged this exact SHA in the job's fresh target dir.
# The signed daemon is running and its source SHA was checked above.
export CUA_E2E_SKIP_BUILD=1
export CUA_E2E_FRESH_FIXTURE_STATE=1
mark_phase "matrix-${LANE}"
echo "[E2E] Running hosted macOS ${LANE} lane"
MATRIX_STATUS=0
if [[ "${LANE}" == browser ]]; then
  # Mirror the Lume gate: the standalone matrix runs against the same
  # installed daemon with the browser grant, with a fresh evidence directory and a
  # repo-owned isolated profile per browser row.
  CUA_TEST_DRIVER_BIN="${CARGO_TARGET_DIR}/release/cua-driver" \
    CUA_E2E_BROWSER_PRODUCTS="${STANDALONE_BROWSER_PRODUCTS}" \
    CUA_E2E_BROWSER_STDERR=1 \
    CUA_E2E_LOG_TO_FILE=1 \
    CUA_E2E_ARTIFACT_DIR="${BROWSER_ARTIFACT_DIR}" \
    bash "${REPO_ROOT}/scripts/ci/run-rust-standalone-browser-e2e.sh" \
    || MATRIX_STATUS=$?
else
  bash "${SCRIPT_DIR}/run-rust-e2e.sh" || MATRIX_STATUS=$?
fi
kill "${WATCHDOG_PID}" >/dev/null 2>&1 || true
wait "${WATCHDOG_PID}" 2>/dev/null || true
WATCHDOG_PID=""
if grep -Fq "restarting" "${BOOTSTRAP_DIR}/daemon-watchdog.log"; then
  echo "The hosted daemon required a watchdog restart during the matrix" >&2
  MATRIX_STATUS=1
fi
exit "${MATRIX_STATUS}"
