# Hyprland plugin requalification, 2026-12-19T18:48:29Z

CI requalification of the Cua Hyprland plugin per Hyprland build. Not native certification and not a package: the reviewed kit/profile process stays the release gate.

| Channel | Hyprland | ABI key | Plugin (refs) | Build | CTest | Load | Input smoke | Status |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| arch | 0.57.2-5 | `9b618bf6d38b2550` | main (`4a18eda833e0`) | pass | pass (24/24) | pass | pass | pass |
| arch | 0.57.2-5 | `9b618bf6d38b2550` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| arch | 0.57.2-5 | `9b618bf6d38b2550` | main, cua-driver-rs-v0.76.4 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-edge | 0.57.2-21 | `4367a883091f33a5` | main, cua-driver-rs-v0.78.1 (`4a18eda833e0`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-edge | 0.57.2-21 | `4367a883091f33a5` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main (`4a18eda833e0`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main, cua-driver-rs-v0.74.6 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | main (`4a18eda833e0`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | main, cua-driver-rs-v0.74.6 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |

## Header and module hashes

| Hyprland | Binary SHA-256 | Header inventory SHA-256 | GCC | Module SHA-256 | Plugin tree |
| --- | --- | --- | --- | --- | --- |
| 0.57.2-21 | `1dd2dd9d6670e7e613e4e8bfc80b0f409342296b4413bb41361e9c83ffeda92c` | `b8e3cdee5f8b96743ed762fcd1a57fff640e88ad071f3fe1107bb3efed85f350` | 16.2.1 20260810 | `7319d44054a30849d3d7bb72cd7284db1eb0ef49bb08e612f3e64f842895717d` | `4a18eda833e0` |
| 0.57.2-21 | `1dd2dd9d6670e7e613e4e8bfc80b0f409342296b4413bb41361e9c83ffeda92c` | `b8e3cdee5f8b96743ed762fcd1a57fff640e88ad071f3fe1107bb3efed85f350` | 16.2.1 20260810 | `b5e6ed4e1702d5b5973c3d30a24b7bc040584f5eac7d24478510143babc99110` | `99899b60460b` |

Upstream Hyprland: [v0.57.2](https://github.com/hyprwm/Hyprland/releases/tag/v0.57.2) (packaged).

Omarchy `cua-hyprland-plugin 0.47.8-30` on omarchy-edge: installable.

Omarchy `cua-hyprland-plugin 0.47.8-24` on omarchy-rc: installable.

Omarchy `cua-hyprland-plugin 0.47.8-24` on omarchy-stable: installable.
