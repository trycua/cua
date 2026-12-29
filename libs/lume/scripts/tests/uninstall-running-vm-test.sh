#!/bin/bash
# Runs uninstall.sh and uninstall-local.sh in a fake HOME that holds a VM in
# use, and checks that no VM loses its disk while it runs. A background process
# that keeps the VM's lock file open stands in for the running VM, and a stub
# for the lume command that can stop it.
set -euo pipefail

SCRIPTS="$(cd "$(dirname "$0")/.." && pwd)"
WORK=$(cd "$(mktemp -d)" && pwd -P)
# Lets every stand-in for a VM end.
trap 'touch "$WORK/end"; wait; rm -rf "$WORK"' EXIT

fail() {
  echo "FAIL: $CASE: $1" >&2
  [ ! -f "$ROOT/output" ] || cat "$ROOT/output" >&2
  exit 1
}

# start_case NAME SCRIPT STOPS: STOPS is whether `stop` ends the VM.
start_case() {
  CASE="$1 ($2)"
  SCRIPT="$2"
  ROOT="$WORK/$1-$2"
  HOME_DIR="$ROOT/home"
  if [ "$SCRIPT" = uninstall.sh ]; then
    STORAGE="$HOME_DIR/.lume"
    COMMAND="$HOME_DIR/.local/bin/lume"
    ARGS=(--purge --force)
  else
    STORAGE="$HOME_DIR/.lume-local"
    COMMAND="$HOME_DIR/.local/bin/lume-local"
    ARGS=(--yes)
  fi
  mkdir -p "$STORAGE/busy vm" "$STORAGE/idle" "$HOME_DIR/.local/bin" "$ROOT/stubs"
  for vm in "busy vm" idle; do
    echo '{}' > "$STORAGE/$vm/config.json"
    echo disk > "$STORAGE/$vm/disk.img"
    : > "$STORAGE/$vm/.run.lock"
  done
  cat > "$COMMAND" <<STUB
#!/bin/bash
# lume-local wrapper, managed by libs/lume/scripts/install-local.sh
echo "\$*" >> "$ROOT/calls"
case "\$1" in
  ls) echo "busy macOS 4 running" ;;
  stop) [ "$3" = no ] || touch "$ROOT/stopped" ;;
esac
STUB
  chmod +x "$COMMAND"
  printf '#!/bin/bash\nexit 0\n' > "$ROOT/stubs/launchctl"
  printf '#!/bin/bash\nexit 1\n' > "$ROOT/stubs/crontab"
  chmod +x "$ROOT/stubs/"*
}

run_vm() {
  (
    exec 9< "$STORAGE/busy vm/.run.lock"
    : > "$ROOT/started"
    while [ ! -e "$ROOT/stopped" ] && [ ! -e "$WORK/end" ]; do sleep 0.1; done
    # What the VM would find on its disk when it ends.
    if [ -s "$STORAGE/busy vm/disk.img" ]; then : > "$ROOT/disk-was-there"; fi
  ) > /dev/null 2>&1 &
  while [ ! -e "$ROOT/started" ]; do sleep 0.1; done
}

uninstall() {
  env -i HOME="$HOME_DIR" PATH="$ROOT/stubs:/usr/bin:/bin:/usr/sbin:/sbin" TERM=dumb \
    /bin/bash "$SCRIPTS/$SCRIPT" "${ARGS[@]}" > "$ROOT/output" 2>&1 < /dev/null
}

for script in uninstall.sh uninstall-local.sh; do
  start_case stops "$script" yes
  run_vm
  uninstall || fail "the uninstall failed"
  grep -q "^stop busy vm --storage $STORAGE\$" "$ROOT/calls" || fail "the running VM was not stopped"
  ! grep -q "^stop idle" "$ROOT/calls" || fail "a VM that does not run was stopped"
  for _ in $(seq 50); do [ ! -e "$ROOT/disk-was-there" ] || break; sleep 0.1; done
  [ -e "$ROOT/disk-was-there" ] || fail "the disk was deleted while the VM ran"
  [ ! -e "$STORAGE" ] && [ ! -e "$COMMAND" ] || fail "something was left behind"

  start_case cannot-stop "$script" no
  run_vm
  if uninstall; then fail "it reports success although the VM runs"; fi
  [ -s "$STORAGE/busy vm/disk.img" ] && [ -s "$STORAGE/idle/disk.img" ] || fail "a disk is gone"
  [ -x "$COMMAND" ] || fail "the command that stops the VM is gone"
  grep -q "still running in $STORAGE: busy vm" "$ROOT/output" || fail "it does not name the VM"

  # Without the command the VM is still found.
  start_case no-command "$script" no
  rm "$COMMAND"
  run_vm
  if uninstall; then fail "it reports success although the VM runs"; fi
  [ -s "$STORAGE/busy vm/disk.img" ] || fail "the disk is gone"

  start_case idle "$script" yes
  uninstall || fail "the uninstall failed"
  [ ! -e "$ROOT/calls" ] || fail "it stopped a VM that does not run"
  [ ! -e "$STORAGE" ] && [ ! -e "$COMMAND" ] || fail "something was left behind"
done

echo "All uninstall tests passed"
