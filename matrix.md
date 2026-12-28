# Hyprland plugin requalification, 2026-12-28T02:49:37Z

CI requalification of the Cua Hyprland plugin per Hyprland build. Not native certification and not a package: the reviewed kit/profile process stays the release gate.

| Channel | Hyprland | ABI key | Plugin (refs) | Build | CTest | Load | Input smoke | Status |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| arch | 0.57.2-5 | `7060960c88d1df56` | main (`4b8f3ad7755b`) | pass | pass (27/27) | pass | pass | pass |
| arch | 0.57.2-5 | `7060960c88d1df56` | main (`7edb81d583c8`) | pass | pass (27/27) | pass | pass | pass |
| arch | 0.57.2-5 | `7060960c88d1df56` | main (`7de62caf7492`) | pass | pass (27/27) | pass | pass | pass |
| arch | 0.57.2-5 | `7060960c88d1df56` | cua-driver-rs-v0.85.1 (`ca39875535ea`) | pass | **FAIL** (26/27) | pass | pass | **FAIL** |
| arch | 0.57.2-5 | `7060960c88d1df56` | main (`1eba9b870075`) | pass | pass (27/27) | pass | pass | pass |
| arch | 0.57.2-5 | `7060960c88d1df56` | main (`438b72782619`) | pass | pass (27/27) | pass | pass | pass |
| arch | 0.57.2-5 | `7060960c88d1df56` | main (`eadabaf0e24a`) | pass | pass (25/25) | pass | pass | pass |
| arch | 0.57.2-5 | `7060960c88d1df56` | main (`5582d5d5f7cf`) | pass | pass (24/24) | pass | pass | pass |
| arch | 0.57.2-5 | `7060960c88d1df56` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| arch | 0.57.2-5 | `7060960c88d1df56` | main, cua-driver-rs-v0.81.0 (`4a18eda833e0`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-edge | 0.57.2-31 | `220212b8696a7f95` | main (`4b8f3ad7755b`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-edge | 0.57.2-31 | `220212b8696a7f95` | main (`7edb81d583c8`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-edge | 0.57.2-31 | `220212b8696a7f95` | cua-driver-rs-v0.86.0 (`1eba9b870075`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-edge | 0.57.2-31 | `220212b8696a7f95` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-edge | 0.57.2-31 | `220212b8696a7f95` | main (`7de62caf7492`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main (`4b8f3ad7755b`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main (`7edb81d583c8`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main (`7de62caf7492`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | cua-driver-rs-v0.85.1 (`ca39875535ea`) | pass | **FAIL** (26/27) | pass | pass | **FAIL** |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main (`1eba9b870075`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main (`438b72782619`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main (`eadabaf0e24a`) | pass | pass (25/25) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main (`5582d5d5f7cf`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main (`4a18eda833e0`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main, cua-driver-rs-v0.74.6 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | main (`4b8f3ad7755b`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | main (`7edb81d583c8`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | main (`7de62caf7492`) | pass | pass (27/27) | pass | pass | pass |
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
| 0.57.2-31 | `e07e422307e70c81d11bd047eb8bee6d8f09a195ccc054d7608eed9d0ce07f3c` | `0d3ac356bfddf0c9c969fbbab282de5f326a295c66584c7baeddf1b15f9b4f0e` | 16.2.1 20260810 | `f79f8f4b725ff7d14a40d680ea3c6868c6d51f1810e9b9b8bb829c4f9ed88a81` | `4b8f3ad7755b` |
| 0.57.2-12.1 | `f6acb61b76ed051f023435a11a304596669b5baa7f2e0894d50f4b8c7ae14749` | `51daf766bd83c034cd1bc59734548112511b69e1cff807794d6f42b4eeecbdf5` | 16.2.1 20260810 | `7dc71ef4bcda7fa37adeb1dde019d920d368a9fad325d8e54bc0b9e3ea2f9ff4` | `4b8f3ad7755b` |
| 0.57.2-5 | `ea127b5f57f4adc41b9a4151033042107300e9292cd21f95d05b007ef33af4a4` | `1280d3094b02d78c1cae9006de849f2c103e4e0ded8509b43c73f96f67783749` | 16.2.1 20260810 | `f79f8f4b725ff7d14a40d680ea3c6868c6d51f1810e9b9b8bb829c4f9ed88a81` | `4b8f3ad7755b` |

Upstream Hyprland: [v0.57.2](https://github.com/hyprwm/Hyprland/releases/tag/v0.57.2) (packaged).

Omarchy `cua-hyprland-plugin 0.47.8-41` on omarchy-edge: installable.

Omarchy `cua-hyprland-plugin 0.47.8-24` on omarchy-rc: installable.

Omarchy `cua-hyprland-plugin 0.47.8-24` on omarchy-stable: installable.
