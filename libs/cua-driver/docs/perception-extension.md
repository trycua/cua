# Optional perception extension

`parse_visual_regions` is a model-neutral Cua Driver tool backed by the
separately installed `cua-perception` extension. It parses one screenshot into
text and icon regions. It does not capture the screen, choose an action, or
send input.

The extension is absent from the default MIT-licensed Driver installation.
Driver startup, capture, parsing, and update checks never install it or
download model weights. A missing extension returns `not_installed`, allowing
the caller to continue with accessibility, the browser view, or its own
visual reasoning.

## Local image CLI

The read-only CLI convenience mode parses an existing local PNG through the
same installed worker and canonical visual-region validation:

```bash
cua-driver perception parse \
  --image /tmp/window.png \
  --capture /tmp/capture.json \
  --json
```

The capture metadata file has this strict shape:

```json
{
  "source": { "kind": "window", "pid": 844, "window_id": 10725 },
  "snapshot_id": "s0000002a",
  "captured_at": "2026-09-18T12:00:00Z"
}
```

For the primary desktop, use
`{"source":{"kind":"primary_desktop","display_id":"primary"}}`.
`snapshot_id` and `captured_at` are optional. The command validates and hashes
the PNG header and declared image bounds, but it does not decode pixels in the
privileged CLI, create or retain a Driver capture, or include the local input
paths in its output. The JSON result has schema `cua.visual_regions_v1` plus a
`local_input` provenance block that sets `action_eligible` to `false` and
`action_authority` to `none`. Its `local_png_<digest>` label uses a separate
namespace from Driver `capture_<namespace>_<sequence>` IDs and cannot authorize
a Driver action.

Because `--json` is required, every failure is written to stdout as one stable
envelope and the process exits nonzero:

```json
{
  "ok": false,
  "error": {
    "code": "invalid_capture_metadata",
    "message": "captured_at must be an RFC3339 timestamp",
    "retryable": false
  }
}
```

CLI admission codes are `invalid_arguments`, `input_open_failed`,
`input_not_regular_file`, `input_too_large`, `input_read_failed`,
`invalid_capture_metadata`, `invalid_png`, and `internal_error`. Worker and
extension failures preserve the visual parsing codes, including
`not_installed`, `artifact_invalid`, `incompatible_protocol`, timeout, worker,
resource-limit, and inference failures. An optional `detail` string provides
diagnostic context and must not be parsed as a stable field.

## Explicit lifecycle

```bash
cua-driver perception install    # the release this Driver was built for
cua-driver perception status     # add --json for scripts
cua-driver perception remove
```

`perception install <version>` selects another published release. The command
downloads `cua-perception-<version>-<target>` from the `cua-perception-v<version>`
GitHub release over HTTPS. Before it unpacks anything it checks the Ed25519
publisher signature over the catalog, that the catalog names the requested
version and target, and the archive's exact size and SHA-256. The archive may
hold only regular files and directories, and no path may leave the bundle.

| Target | Catalog | Archive |
| --- | --- | --- |
| macOS arm64 | `cua-perception-<version>-aarch64-apple-darwin.catalog.json` | `cua-perception-<version>-aarch64-apple-darwin.tar.gz` |
| Linux x64 | `cua-perception-<version>-x86_64-unknown-linux-gnu.catalog.json` | `cua-perception-<version>-x86_64-unknown-linux-gnu.tar.gz` |
| Windows x64 | `cua-perception-<version>-x86_64-pc-windows-msvc.catalog.json` | `cua-perception-<version>-x86_64-pc-windows-msvc.tar.gz` |

The release also carries each target's SBOM, redacted provenance, runtime
contract, the release gate's install evidence, and a `SHA256SUMS` file. Read
the license and notices before installing: they are listed under
[Distribution boundary](#distribution-boundary), and the installed copy is in
the bundle's `notices` directory.

One bundle is installed at a time, in `perception` under the Driver home
(`~/.cua-driver`, or `CUA_DRIVER_RS_HOME`). A new bundle is unpacked beside it
and swapped in with a rename, so a failed install keeps the previous one. The
worker checks its model and runtime digests again every time it loads them.
Install and remove also delete `extensions/cua-perception`, where earlier
Drivers kept this bundle. Neither changes an external `cua-som` installation.

Install and remove take effect on a running Driver without a restart: a daemon
or `cua-driver mcp` session looks at the installed bundle before each
`parse_visual_regions` call. A parse that is already running finishes with the
version it started with. On Windows the command can fail while a parse still
uses the old files; run it again when the parse has finished.

### Development

`perception install --local <archive-or-dir>` installs a bundle you built. It
has the same layout and compatibility checks but no publisher signature, and
`status` reports its `source` as `local`. `CUA_PERCEPTION_BIN` replaces only the
worker executable. The worker then uses the models of the bundle it sits in,
or else those of the installed one.

## Release publication

Cua Perception follows Release Please with no manual publish step. Merging its
release pull request bumps `VERSION`, and the release workflow anchors the
merged commit with a lightweight `cua-perception-v<version>` tag. That tag push
runs `.github/workflows/cd-cua-perception.yml`, which:

1. requires the tag to be a lightweight tag on `main` that matches `VERSION`;
2. verifies the reviewed OmniParser ONNX conversion against
   `scripts/artifacts.lock.json`;
3. builds the worker on each target, assembles the bundle, and runs its health
   check, self-test, and real parse. On macOS it first signs the worker and
   ONNX Runtime with the Developer ID identity and the hardened runtime, and
   afterwards has Apple notarize those exact files;
4. re-verifies, packages, and signs each target in the reviewed candidate
   workflow, whose signing job runs in the `cua-perception-candidate-signing`
   environment;
5. requires every macOS binary in the packaged archive to be signed and
   notarized, then installs the published Cua Driver with its canonical installer on each
   target, checks the archive against the signed catalog, and runs
   `perception install --local`, `status`, `parse`, and `remove`; and
6. publishes the verified assets only when every job passed for the exact tag
   commit.

Pull requests that change this pipeline run steps 1 through 3 plus an unsigned
package and the same install check with a Driver built from source. They never
sign or publish.

`perception install` without a version installs `DEFAULT_VERSION` in
`crates/cua-driver/src/perception_install.rs`. Advance it after the release is
public.

After publication, the capture lane of the canonical macOS, Windows, and Linux
X11 desktop E2E runs `perception install` for a published version and then the
full capture-bound loop below against a visual-only fixture. The row is
described in [the test matrix](test-matrix.md).

## Capture-bound parse and action

Keep capture, parse, action, and reobservation on one persistent MCP connection
or typed SDK runtime. CLI calls share captures only when they pass the same
`--session`.

1. Call `get_window_state` for the exact native `(pid, window_id)` target. Use
   `get_desktop_state` only when full-desktop observation is explicitly allowed
   and a window capture cannot represent the task.
2. Retain the returned native `capture_id`, source, PNG dimensions, and
   action-coordinate mapping. An accessibility `snapshot_id` is a different
   identity.
3. Call `parse_visual_regions` with that capture ID and bounded `kinds`,
   `min_confidence`, and `max_regions` options.
4. Prefer a current accessibility element or page selector. If pixels are
   required, choose a point inside one current region and send one `click` with
   `x`, `y`, the exact target, `delivery_mode`, and the same `capture_id`.
5. Reobserve after every action attempt. Never remove `capture_id` and retry an
   expired, stale, retired, or mismatched capture as an unbound click.

Capture-bound click refusals use one shared code table on every platform,
owned by `CaptureActionError::wire_code` in `cua-driver-core`:
`capture_id_invalid`, `capture_not_found`, `capture_expired`,
`capture_generation_mismatch`, `capture_target_mismatch`,
`capture_coordinate_invalid`, and `capture_frame_mismatch`. Live-target
inspection failures before admission remain adapter-owned
(`capture_action_refused` on Windows and Linux, `capture_target_mismatch` on
macOS).

A capture-bound click consumes the capture before native dispatch. At most one
action may derive from a capture. Capture again after an action, timeout,
unknown result, resize, move, scroll, navigation, display-layout change, or
target-identity change.

Window parsing does not imply background input support. Driver first applies
the selected platform's normal background route. A structured
`background_unavailable` refusal does not authorize a foreground retry.
`delivery_mode:"foreground"` may change focus, workspace, or the system cursor
and requires the workflow's existing foreground authorization. Desktop input
is foreground/system input even when the parsed screenshot came from Driver.

## Worker boundary and errors

The Driver starts a worker for each parse and ends it afterwards. The worker
receives only the admitted PNG and bounded parse options, through its standard
streams, and inherits none of the Driver's environment. It links no network or
desktop crate, and does not require Python. The operating system enforces:

| Platform | Limits on the worker |
| --- | --- |
| Linux | Landlock allows only system libraries, its own bundle and its scratch directory; seccomp denies sockets and new processes; memory and CPU time are limited |
| macOS | Seatbelt allows only system libraries, its own bundle and its scratch directory, and denies the network; memory and CPU time are limited |
| Windows | A Job Object limits memory and CPU time, allows one process, and denies the clipboard and other processes' windows |

On every platform the worker ends when the Driver does. Windows does not
restrict the files or network the worker could reach. There it runs with the
user's own rights, so the publisher signature is what vouches for it.

Treat `capture_not_found`, `capture_expired`, `capture_stale`, and
`capture_generation_mismatch` as a request to capture again. Preserve
`unsupported_target` and `unsupported_platform` as explicit limitations. Stop
using the extension after `incompatible_protocol` or `artifact_invalid` until
`perception status` or a new install explains it. Never act from a partial result
after a worker failure, timeout, invalid frame, or resource-limit error.

## Distribution boundary

The extension artifact has its own license and source obligations. The release
ledgers identify the OmniParser detector artifact as AGPL-3.0-only and the
PP-OCR detector and recognizer artifacts as Apache-2.0. Each release's SBOM
records the exact version and hash of the ONNX Runtime it packages. Read the
[perception third-party notices](perception-third-party-notices.md), including
its precautions for redistribution and hosted services. A release
must include the reviewed notices, ledgers, SBOM, source/conversion materials,
and any corresponding-source offer required for the way the artifact is
distributed or offered over a network.
