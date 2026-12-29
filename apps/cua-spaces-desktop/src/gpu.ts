// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Hardware video decode for the page's WebCodecs (docs/video.md). Chromium
// decodes H.264 on the GPU by itself on macOS (VideoToolbox) and Windows
// (Media Foundation / D3D11); on Linux it ships VA-API decode off, so it is
// turned on here (the GL path, with zero copy where the driver allows it).
// The GPU blocklist still applies: a driver Chromium knows to be broken
// decodes in software, as does any machine without a decoder (the page then
// falls back to software by itself). `CUA_SPACES_VIDEO_DECODE=software`
// turns hardware decode off, to compare.
//
// Linux safe GPU mode (#6113): on some drivers (NVIDIA under Wayland) the GPU
// process crashes or stops relaunching, and Chromium then ends the whole app
// ("GPU process isn't usable. Goodbye."). The app notes that failure in its
// settings, with the Chromium version, and starts the next time with the GPU
// off, as the reporter's working launch did. A Chromium update retries the
// GPU. `CUA_SPACES_GPU=off` forces safe mode, `CUA_SPACES_GPU=on` refuses it.
// No Electron here.

/** The Linux features that turn VA-API decode on (Chromium's current names). */
export const LINUX_DECODE_FEATURES = ["AcceleratedVideoDecodeLinuxGL", "AcceleratedVideoDecodeLinuxZeroCopyGL"];

/** The command-line switches for video decode on `platform`, merged with any `--enable-features` already given. */
export function videoDecodeSwitches(platform: NodeJS.Platform, env: NodeJS.ProcessEnv, enabledFeatures: string, safeGpu = false): [string, string?][] {
  if (safeGpu || env.CUA_SPACES_VIDEO_DECODE === "software") return [["disable-accelerated-video-decode"]];
  if (platform !== "linux") return [];
  const features = enabledFeatures.split(",").filter(Boolean);
  for (const f of LINUX_DECODE_FEATURES) if (!features.includes(f)) features.push(f);
  return [["enable-features", features.join(",")]];
}

/** Applies them to Electron's command line (before the app is ready). */
export function applyVideoDecodeSwitches(
  commandLine: { getSwitchValue(name: string): string; appendSwitch(name: string, value?: string): void },
  platform: NodeJS.Platform,
  env: NodeJS.ProcessEnv,
  safeGpu = false,
): void {
  for (const [name, value] of videoDecodeSwitches(platform, env, commandLine.getSwitchValue("enable-features"), safeGpu)) commandLine.appendSwitch(name, value);
}

/** A GPU process failure the app saw, kept in settings (`gpuFailure`). */
export interface GpuFailure {
  /** The Chromium version it happened under (`process.versions.chrome`). */
  chrome: string;
  /** Electron's `child-process-gone` reason. */
  reason: string;
  at: string;
}

/** The `child-process-gone` reasons that mean the GPU itself failed (not a quit, kill or clean exit). */
export const GPU_FAILURE_REASONS = ["crashed", "oom", "launch-failed", "integrity-failure", "abnormal-exit"];

/** The GPU process went away because it failed (Electron's `child-process-gone` details). */
export function isGpuFailure(details: { type: string; reason: string }): boolean {
  return details.type === "GPU" && GPU_FAILURE_REASONS.includes(details.reason);
}

/** Start with the GPU off: forced by `CUA_SPACES_GPU`, or on Linux after a GPU failure under this Chromium. */
export function safeGpuMode(platform: NodeJS.Platform, env: NodeJS.ProcessEnv, failure: GpuFailure | undefined, chrome: string): boolean {
  if (env.CUA_SPACES_GPU === "off") return true;
  if (env.CUA_SPACES_GPU === "on") return false;
  return platform === "linux" && chrome.length > 0 && failure?.chrome === chrome;
}

/** Safe mode's switches: software compositing, no GPU sandbox (the reporter's working launch, #6113). */
export const SAFE_GPU_SWITCHES = ["disable-gpu", "disable-gpu-sandbox"];

/** All the GPU switches for this launch, before the app is ready. */
export function applyGpuSwitches(
  commandLine: { getSwitchValue(name: string): string; appendSwitch(name: string, value?: string): void },
  platform: NodeJS.Platform,
  env: NodeJS.ProcessEnv,
  safeGpu: boolean,
): void {
  if (safeGpu) for (const name of SAFE_GPU_SWITCHES) commandLine.appendSwitch(name);
  applyVideoDecodeSwitches(commandLine, platform, env, safeGpu);
}
