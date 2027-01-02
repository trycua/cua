# NixOS VM integration test for the host policy file.
{
  pkgs,
  cuaDriver,
  ...
}:

let
  testCommand = ''
    set -euo pipefail
    cat > /tmp/policy.yaml <<'POLICY'
    desktop: false
    disabled_tools:
      - type_text
    POLICY
    cat > /tmp/retired.yaml <<'POLICY'
    allow:
      tools:
        - click
    POLICY

    socket=/tmp/cua-driver-policy-yaml.sock
    export CUA_DRIVER_RS_TELEMETRY_ENABLED=false
    # A limit this version does not have must stop it, not be ignored.
    if CUA_DRIVER_POLICY_FILE=/tmp/retired.yaml \
      timeout 20 cua-driver serve --socket "$socket" --no-overlay 2>/tmp/retired.log; then
      echo "served with a retired policy" >&2
      exit 1
    fi
    grep -F /tmp/retired.yaml /tmp/retired.log >/dev/null
    test ! -e "$socket"

    CUA_DRIVER_POLICY_FILE=/tmp/policy.yaml \
      cua-driver serve --socket "$socket" --no-overlay >/tmp/daemon.log 2>&1 &
    daemon_pid=$!
    trap 'kill "$daemon_pid" 2>/dev/null || true' EXIT
    for _ in $(seq 1 200); do
      cua-driver status --socket "$socket" >/dev/null 2>&1 && break
      sleep 0.05
    done
    cua-driver status --socket "$socket" | grep -F "type_text off" >/dev/null

    primitive() {
      python3 ''${../../../scripts/ci/lib/driver_primitives.py} "$socket" "$@"
    }
    primitive get_config >/dev/null
    for call in 'type_text {"text":"blocked"}' 'click {"scope":"desktop","x":5,"y":5}'; do
      if primitive "''${call%% *}" "''${call#* }" 2>/tmp/refusal; then
        echo "the policy did not stop $call" >&2
        exit 1
      fi
      grep -F "The host policy" /tmp/refusal >/dev/null
    done
  '';
in
pkgs.testers.runNixOSTest {
  name = "cua-driver-policy-yaml";

  nodes.machine = {
    environment.systemPackages = [
      cuaDriver
      pkgs.python3
    ];
  };

  testScript = ''
    start_all()
    machine.succeed(${builtins.toJSON testCommand})
  '';
}
