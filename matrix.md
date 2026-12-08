# Hyprland plugin requalification, 2026-12-08T22:49:16Z

CI requalification of the Cua Hyprland plugin per Hyprland build. Not native certification and not a package: the reviewed kit/profile process stays the release gate.

| Channel | Hyprland | ABI key | Plugin (refs) | Build | CTest | Load | Input smoke | Status |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| arch | 0.57.2-4 | `e81528fc277981fe` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| arch | 0.57.2-4 | `e81528fc277981fe` | main, cua-driver-rs-v0.74.1 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-edge | 0.57.2-17 | `696223d72b1cc79b` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-edge | 0.57.2-17 | `696223d72b1cc79b` | main, cua-driver-rs-v0.74.1 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-rc | 0.57.2-12 | `391499c4e6331260` | main, cua-driver-rs-v0.73.3 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-rc | 0.57.2-12 | `391499c4e6331260` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-stable | 0.57.2-12 | `391499c4e6331260` | main, cua-driver-rs-v0.73.3 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-stable | 0.57.2-12 | `391499c4e6331260` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |

## Header and module hashes

| Hyprland | Binary SHA-256 | Header inventory SHA-256 | GCC | Module SHA-256 | Plugin tree |
| --- | --- | --- | --- | --- | --- |
| 0.57.2-17 | `438b8fad9d4aa8832f34f4c5402500010c364f949a0ac9112a2bd23a0916c2b4` | `b8e3cdee5f8b96743ed762fcd1a57fff640e88ad071f3fe1107bb3efed85f350` | 16.2.1 20260810 | `7319d44054a30849d3d7bb72cd7284db1eb0ef49bb08e612f3e64f842895717d` | `135325af5f0d` |
| 0.57.2-17 | `438b8fad9d4aa8832f34f4c5402500010c364f949a0ac9112a2bd23a0916c2b4` | `b8e3cdee5f8b96743ed762fcd1a57fff640e88ad071f3fe1107bb3efed85f350` | 16.2.1 20260810 | `b5e6ed4e1702d5b5973c3d30a24b7bc040584f5eac7d24478510143babc99110` | `99899b60460b` |
| 0.57.2-4 | `0524e29bf4587975a74c1250daa63729677204e46c15d8f34fb9f4eb6d83e300` | `1280d3094b02d78c1cae9006de849f2c103e4e0ded8509b43c73f96f67783749` | 16.2.1 20260810 | `7319d44054a30849d3d7bb72cd7284db1eb0ef49bb08e612f3e64f842895717d` | `135325af5f0d` |
| 0.57.2-4 | `0524e29bf4587975a74c1250daa63729677204e46c15d8f34fb9f4eb6d83e300` | `1280d3094b02d78c1cae9006de849f2c103e4e0ded8509b43c73f96f67783749` | 16.2.1 20260810 | `b5e6ed4e1702d5b5973c3d30a24b7bc040584f5eac7d24478510143babc99110` | `99899b60460b` |

Upstream Hyprland: [v0.57.2](https://github.com/hyprwm/Hyprland/releases/tag/v0.57.2) (packaged).

Omarchy `cua-hyprland-plugin 0.47.8-23` on omarchy-edge: installable.

Omarchy `cua-hyprland-plugin 0.47.8-15` on omarchy-rc: installable.

Omarchy `cua-hyprland-plugin 0.47.8-15` on omarchy-stable: installable.
