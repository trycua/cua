export interface SandboxPreset {
  id: string;
  name: string;
  description: string;
  image: string;
  apiPort: number;
  dockerCommand: string;
  prerequisites: string;
  /** How to open the desktop: the image's own viewer refuses to be embedded in another page. */
  screenNote: string;
  icon: 'linux' | 'windows' | 'android' | 'macos';
}

// The image runs cua-spacesd (gRPC on :3211) and no VNC server. cua-spacesd always requires a
// token: the image generates one at start unless CUA_ENV_TOKEN is set. Publish the port on
// loopback only.
// TODO(cua-sdk): the playground's agent loop still needs an agent endpoint
// (POST /responses); drive these presets through @trycua/cua once it exists.
export const SANDBOX_PRESETS: SandboxPreset[] = [
  {
    id: 'xfce',
    name: 'Linux (XFCE)',
    description: 'Lightweight Linux desktop with XFCE window manager',
    image: 'ghcr.io/trycua/linux:24.04',
    apiPort: 3211,
    dockerCommand:
      'docker run --rm -it --shm-size=512m -p 127.0.0.1:3211:3211 ghcr.io/trycua/linux:24.04',
    prerequisites: 'Docker installed and running',
    screenNote:
      'The screen is not shown in the playground. Open it with the cua CLI: https://cua.ai/docs/cua-sdk/guides/spacesd',
    icon: 'linux',
  },
];

/** macOS preset is informational only (not Docker-based, uses lume run) */
export const MACOS_PRESET = {
  id: 'macos-lume',
  name: 'macOS (Lume)',
  description: 'Native macOS VM via Lume (Apple Silicon only)',
  icon: 'macos' as const,
  command: 'lume run',
  note: 'Requires Lume CLI installed on macOS with Apple Silicon. Not Docker-based.',
};
