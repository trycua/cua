# Hyprland plugin requalification, 2026-12-26T06:50:04Z

CI requalification of the Cua Hyprland plugin per Hyprland build. Not native certification and not a package: the reviewed kit/profile process stays the release gate.

| Channel | Hyprland | ABI key | Plugin (refs) | Build | CTest | Load | Input smoke | Status |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| arch | 0.57.2-5 | `7060960c88d1df56` | cua-driver-rs-v0.85.1 (`ca39875535ea`) | pass | **FAIL** (26/27) | pass | pass | **FAIL** |
| arch | 0.57.2-5 | `7060960c88d1df56` | main (`1eba9b870075`) | pass | pass (27/27) | pass | pass | pass |
| arch | 0.57.2-5 | `7060960c88d1df56` | main (`438b72782619`) | pass | pass (27/27) | pass | pass | pass |
| arch | 0.57.2-5 | `7060960c88d1df56` | main (`eadabaf0e24a`) | pass | pass (25/25) | pass | pass | pass |
| arch | 0.57.2-5 | `7060960c88d1df56` | main (`5582d5d5f7cf`) | pass | pass (24/24) | pass | pass | pass |
| arch | 0.57.2-5 | `7060960c88d1df56` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| arch | 0.57.2-5 | `7060960c88d1df56` | main, cua-driver-rs-v0.81.0 (`4a18eda833e0`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-edge | 0.57.2-30 | `1787d11964e53af7` | main, cua-driver-rs-v0.86.0 (`1eba9b870075`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-edge | 0.57.2-30 | `1787d11964e53af7` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | cua-driver-rs-v0.85.1 (`ca39875535ea`) | pass | **FAIL** (26/27) | pass | pass | **FAIL** |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main (`1eba9b870075`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main (`438b72782619`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main (`eadabaf0e24a`) | pass | pass (25/25) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main (`5582d5d5f7cf`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main (`4a18eda833e0`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main, cua-driver-rs-v0.74.6 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | cua-driver-rs-v0.85.1 (`ca39875535ea`) | pass | **FAIL** (26/27) | pass | pass | **FAIL** |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | main (`1eba9b870075`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | main (`438b72782619`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | main (`eadabaf0e24a`) | pass | pass (25/25) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | main (`5582d5d5f7cf`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | main (`4a18eda833e0`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | main, cua-driver-rs-v0.74.6 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |

## Header and module hashes

| Hyprland | Binary SHA-256 | Header inventory SHA-256 | GCC | Module SHA-256 | Plugin tree |
| --- | --- | --- | --- | --- | --- |
| 0.57.2-30 | `d9478d789e274dc55970965578099cc3396a7f2485b864000b25089393802d30` | `0d3ac356bfddf0c9c969fbbab282de5f326a295c66584c7baeddf1b15f9b4f0e` | 16.2.1 20260810 | `f79f8f4b725ff7d14a40d680ea3c6868c6d51f1810e9b9b8bb829c4f9ed88a81` | `1eba9b870075` |
| 0.57.2-30 | `d9478d789e274dc55970965578099cc3396a7f2485b864000b25089393802d30` | `0d3ac356bfddf0c9c969fbbab282de5f326a295c66584c7baeddf1b15f9b4f0e` | 16.2.1 20260810 | `b5e6ed4e1702d5b5973c3d30a24b7bc040584f5eac7d24478510143babc99110` | `99899b60460b` |

Upstream Hyprland: [v0.57.2](https://github.com/hyprwm/Hyprland/releases/tag/v0.57.2) (packaged).

Omarchy `cua-hyprland-plugin 0.47.8-40` on omarchy-edge: installable.

Omarchy `cua-hyprland-plugin 0.47.8-24` on omarchy-rc: installable.

Omarchy `cua-hyprland-plugin 0.47.8-24` on omarchy-stable: installable.
