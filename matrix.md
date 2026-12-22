# Hyprland plugin requalification, 2026-12-22T06:51:17Z

CI requalification of the Cua Hyprland plugin per Hyprland build. Not native certification and not a package: the reviewed kit/profile process stays the release gate.

| Channel | Hyprland | ABI key | Plugin (refs) | Build | CTest | Load | Input smoke | Status |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| arch | 0.57.2-5 | `7060960c88d1df56` | main (`eadabaf0e24a`) | pass | pass (25/25) | pass | pass | pass |
| arch | 0.57.2-5 | `7060960c88d1df56` | main (`5582d5d5f7cf`) | pass | pass (24/24) | pass | pass | pass |
| arch | 0.57.2-5 | `7060960c88d1df56` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| arch | 0.57.2-5 | `7060960c88d1df56` | main, cua-driver-rs-v0.81.0 (`4a18eda833e0`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-edge | 0.57.2-25 | `7e3db645a61803b9` | main (`eadabaf0e24a`) | pass | pass (25/25) | pass | pass | pass |
| omarchy-edge | 0.57.2-25 | `7e3db645a61803b9` | main, cua-driver-rs-v0.82.1 (`5582d5d5f7cf`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-edge | 0.57.2-25 | `7e3db645a61803b9` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main (`eadabaf0e24a`) | pass | pass (25/25) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main (`5582d5d5f7cf`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main (`4a18eda833e0`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-rc | 0.57.2-12.1 | `22c5514103f552f2` | main, cua-driver-rs-v0.74.6 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | main (`eadabaf0e24a`) | pass | pass (25/25) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | main (`5582d5d5f7cf`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | main (`4a18eda833e0`) | pass | pass (24/24) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| omarchy-stable | 0.57.2-12.1 | `22c5514103f552f2` | main, cua-driver-rs-v0.74.6 (`135325af5f0d`) | pass | pass (24/24) | pass | pass | pass |

## Header and module hashes

| Hyprland | Binary SHA-256 | Header inventory SHA-256 | GCC | Module SHA-256 | Plugin tree |
| --- | --- | --- | --- | --- | --- |
| 0.57.2-12.1 | `f6acb61b76ed051f023435a11a304596669b5baa7f2e0894d50f4b8c7ae14749` | `51daf766bd83c034cd1bc59734548112511b69e1cff807794d6f42b4eeecbdf5` | 16.2.1 20260810 | `b5cec8291260c5a9c62f7225299465b45e61231c3f4a218810f5680edbc74426` | `eadabaf0e24a` |
| 0.57.2-5 | `ea127b5f57f4adc41b9a4151033042107300e9292cd21f95d05b007ef33af4a4` | `1280d3094b02d78c1cae9006de849f2c103e4e0ded8509b43c73f96f67783749` | 16.2.1 20260810 | `57fef4904bd70c3bdaad6c31cf9de1cab6b5ee52a32eafe81f24713cbf082c88` | `eadabaf0e24a` |
| 0.57.2-25 | `55b3563938a1bab1fd23b4d9b68743586302e137f5720ba7ebac55cfbe63c86e` | `b8e3cdee5f8b96743ed762fcd1a57fff640e88ad071f3fe1107bb3efed85f350` | 16.2.1 20260810 | `57fef4904bd70c3bdaad6c31cf9de1cab6b5ee52a32eafe81f24713cbf082c88` | `eadabaf0e24a` |

Upstream Hyprland: [v0.57.2](https://github.com/hyprwm/Hyprland/releases/tag/v0.57.2) (packaged).

Omarchy `cua-hyprland-plugin 0.47.8-36` on omarchy-edge: installable.

Omarchy `cua-hyprland-plugin 0.47.8-24` on omarchy-rc: installable.

Omarchy `cua-hyprland-plugin 0.47.8-24` on omarchy-stable: installable.
