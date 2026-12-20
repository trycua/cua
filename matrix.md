# Hyprland plugin requalification, 2026-12-20T14:49:09Z

CI requalification of the Cua Hyprland plugin per Hyprland build. Not native certification and not a package: the reviewed kit/profile process stays the release gate.

| Channel | Hyprland | ABI key | Plugin (refs) | Build | CTest | Load | Input smoke | Status |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| arch | 0.57.2-5 | `7060960c88d1df56` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| arch | 0.57.2-5 | `7060960c88d1df56` | main, cua-driver-rs-v0.81.0 (`4a18eda833e0`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-edge | 0.57.2-23 | `456d19a333470ec2` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-edge | 0.57.2-23 | `456d19a333470ec2` | main, cua-driver-rs-v0.79.3 (`4a18eda833e0`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main (`4a18eda833e0`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main, cua-driver-rs-v0.74.6 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | main (`4a18eda833e0`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | main, cua-driver-rs-v0.74.6 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |

## Header and module hashes

| Hyprland | Binary SHA-256 | Header inventory SHA-256 | GCC | Module SHA-256 | Plugin tree |
| --- | --- | --- | --- | --- | --- |
| 0.57.2-5 | `ea127b5f57f4adc41b9a4151033042107300e9292cd21f95d05b007ef33af4a4` | `1280d3094b02d78c1cae9006de849f2c103e4e0ded8509b43c73f96f67783749` | 16.2.1 20260810 | `7319d44054a30849d3d7bb72cd7284db1eb0ef49bb08e612f3e64f842895717d` | `4a18eda833e0` |
| 0.57.2-5 | `ea127b5f57f4adc41b9a4151033042107300e9292cd21f95d05b007ef33af4a4` | `1280d3094b02d78c1cae9006de849f2c103e4e0ded8509b43c73f96f67783749` | 16.2.1 20260810 | `b5e6ed4e1702d5b5973c3d30a24b7bc040584f5eac7d24478510143babc99110` | `99899b60460b` |

Upstream Hyprland: [v0.57.2](https://github.com/hyprwm/Hyprland/releases/tag/v0.57.2) (packaged).

Omarchy `cua-hyprland-plugin 0.47.8-32` on omarchy-edge: installable.

Omarchy `cua-hyprland-plugin 0.47.8-24` on omarchy-rc: installable.

Omarchy `cua-hyprland-plugin 0.47.8-24` on omarchy-stable: installable.
