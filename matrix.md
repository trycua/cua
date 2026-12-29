# Hyprland plugin requalification, 2026-12-29T02:55:45Z

CI requalification of the Cua Hyprland plugin per Hyprland build. Not native certification and not a package: the reviewed kit/profile process stays the release gate.

| Channel | Hyprland | ABI key | Plugin (refs) | Build | CTest | Load | Input smoke | Status |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| arch | 0.57.2-6 | `4ca111ce04809e58` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
| arch | 0.57.2-6 | `4ca111ce04809e58` | cua-driver-rs-v0.87.0 (`7edb81d583c8`) | pass | pass (27/27) | pass | pass | pass |
| arch | 0.57.2-6 | `4ca111ce04809e58` | main (`4b8f3ad7755b`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-edge | 0.57.2-33 | `57fdd6a0857fc477` | cua-driver-rs-v0.87.0 (`7edb81d583c8`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-edge | 0.57.2-33 | `57fdd6a0857fc477` | main (`4b8f3ad7755b`) | pass | pass (27/27) | pass | pass | pass |
| omarchy-edge | 0.57.2-33 | `57fdd6a0857fc477` | cua-driver-rs-v0.47.8 (`99899b60460b`) | pass | pass (21/21) | pass | pass | pass |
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
| 0.57.2-33 | `dafc9317ef8e86d6b562a43b4abe522d7ba101d646eed74a9ddc11091f212434` | `1430df9829622b146287530ae023d8a0858d0ad492294f8e34bf11521277c0cd` | 16.2.1 20260810 | `1bedca029e48db78c2fa4fbfb089d2dc98d9cfabbb8e9cec1005d344dcf9d362` | `7edb81d583c8` |
| 0.57.2-33 | `dafc9317ef8e86d6b562a43b4abe522d7ba101d646eed74a9ddc11091f212434` | `1430df9829622b146287530ae023d8a0858d0ad492294f8e34bf11521277c0cd` | 16.2.1 20260810 | `1bedca029e48db78c2fa4fbfb089d2dc98d9cfabbb8e9cec1005d344dcf9d362` | `4b8f3ad7755b` |
| 0.57.2-33 | `dafc9317ef8e86d6b562a43b4abe522d7ba101d646eed74a9ddc11091f212434` | `1430df9829622b146287530ae023d8a0858d0ad492294f8e34bf11521277c0cd` | 16.2.1 20260810 | `2347d8eebb1ac71f16a0a9d1858e65d789914971fbb6c22b938d8c9c70b30fde` | `99899b60460b` |
| 0.57.2-32 | `dafc9317ef8e86d6b562a43b4abe522d7ba101d646eed74a9ddc11091f212434` | `1430df9829622b146287530ae023d8a0858d0ad492294f8e34bf11521277c0cd` | 16.2.1 20260810 | `1bedca029e48db78c2fa4fbfb089d2dc98d9cfabbb8e9cec1005d344dcf9d362` | `7edb81d583c8` |
| 0.57.2-32 | `dafc9317ef8e86d6b562a43b4abe522d7ba101d646eed74a9ddc11091f212434` | `1430df9829622b146287530ae023d8a0858d0ad492294f8e34bf11521277c0cd` | 16.2.1 20260810 | `1bedca029e48db78c2fa4fbfb089d2dc98d9cfabbb8e9cec1005d344dcf9d362` | `4b8f3ad7755b` |
| 0.57.2-6 | `5723b927998d7b21be93cd59aec9127449dc7adde88a2385e6ba1e5c0c14a190` | `a285e86f30e70611f214ec51b881c97825b4db43b537071b8efd319c831b09c6` | 16.2.1 20260810 | `2347d8eebb1ac71f16a0a9d1858e65d789914971fbb6c22b938d8c9c70b30fde` | `99899b60460b` |
| 0.57.2-6 | `5723b927998d7b21be93cd59aec9127449dc7adde88a2385e6ba1e5c0c14a190` | `a285e86f30e70611f214ec51b881c97825b4db43b537071b8efd319c831b09c6` | 16.2.1 20260810 | `1bedca029e48db78c2fa4fbfb089d2dc98d9cfabbb8e9cec1005d344dcf9d362` | `7edb81d583c8` |
| 0.57.2-32 | `dafc9317ef8e86d6b562a43b4abe522d7ba101d646eed74a9ddc11091f212434` | `1430df9829622b146287530ae023d8a0858d0ad492294f8e34bf11521277c0cd` | 16.2.1 20260810 | `2347d8eebb1ac71f16a0a9d1858e65d789914971fbb6c22b938d8c9c70b30fde` | `99899b60460b` |
| 0.57.2-6 | `5723b927998d7b21be93cd59aec9127449dc7adde88a2385e6ba1e5c0c14a190` | `a285e86f30e70611f214ec51b881c97825b4db43b537071b8efd319c831b09c6` | 16.2.1 20260810 | `1bedca029e48db78c2fa4fbfb089d2dc98d9cfabbb8e9cec1005d344dcf9d362` | `4b8f3ad7755b` |
| 0.57.2-12.1 | `f6acb61b76ed051f023435a11a304596669b5baa7f2e0894d50f4b8c7ae14749` | `51daf766bd83c034cd1bc59734548112511b69e1cff807794d6f42b4eeecbdf5` | 16.2.1 20260810 | `7dc71ef4bcda7fa37adeb1dde019d920d368a9fad325d8e54bc0b9e3ea2f9ff4` | `4b8f3ad7755b` |

Upstream Hyprland: [v0.57.2](https://github.com/hyprwm/Hyprland/releases/tag/v0.57.2) (packaged).

Omarchy `cua-hyprland-plugin 0.47.8-43` on omarchy-edge: installable.

Omarchy `cua-hyprland-plugin 0.47.8-24` on omarchy-rc: installable.

Omarchy `cua-hyprland-plugin 0.47.8-24` on omarchy-stable: installable.
