<div align="center">
  <a href="https://cua.ai" target="_blank" rel="noopener noreferrer">
    <picture>
      <source media="(prefers-color-scheme: dark)" alt="Cua logo" width="150" srcset="img/logo_white.svg">
      <source media="(prefers-color-scheme: light)" alt="Cua logo" width="150" srcset="img/logo_black.svg">
      <img alt="Cua logo" width="150" src="img/logo_black.svg">
    </picture>
  </a>

  <p align="center"><strong>Automate any desktop with Cua Driver. Scale to Dedicated macOS environments on Cua Cloud.</strong><br>Cua Driver gives any agent open-source GUI and browser automation over CLI and MCP. When you need parallel runs or isolated macOS desktops, Cua Cloud runs Dedicated macOS environments on dedicated Apple silicon with the same tool schema. This repository also holds Cua Spaces (the free bring-your-own-computer desktop app), the Cua SDK and CLI, Lume, and Cua Bench.</p>

  <p align="center"><strong><a href="#cua-driver">Install Cua Driver</a></strong> · <strong><a href="https://cua.ai/cloud">Explore Cua Cloud</a></strong> · <a href="https://cua.ai/spaces">Cua Spaces (free)</a></p>

  <p align="center">
    <a href="https://cua.ai" target="_blank" rel="noopener noreferrer"><img src="https://img.shields.io/badge/cua.ai-0ea5e9" alt="cua.ai"></a>
    <a href="https://discord.gg/mVnXXpdE85" target="_blank" rel="noopener noreferrer"><img src="https://img.shields.io/badge/Discord-Join%20Server-10b981?logo=discord&logoColor=white" alt="Discord"></a>
    <a href="https://x.com/trycua" target="_blank" rel="noopener noreferrer"><img src="https://img.shields.io/twitter/follow/trycua?style=social" alt="Twitter"></a>
    <a href="https://cua.ai/docs" target="_blank" rel="noopener noreferrer"><img src="https://img.shields.io/badge/Docs-0ea5e9.svg" alt="Documentation"></a>
    <br>
<a href="https://www.star-history.com/#trycua/cua" target="_blank" rel="noopener noreferrer"><img src="https://api.star-history.com/badge?repo=trycua/cua&type=trending" alt="trycua/cua | GitHub Trending on Star History" width="266" height="64"/></a>
  </p>

</div>

## Choose your path

Start locally with **Cua Driver**, then scale the same MCP workflow to **Dedicated macOS environments** on **Cua Cloud** when you need parallel runs or isolated macOS desktops.

<div align="center">
  <table width="100%">
    <tr>
      <td align="center" valign="top" width="33.33%">
        <a href="https://cua.ai/cloud#access">
          <img src="img/card-cua-cloud.webp" alt="Cua Cloud: dedicated macOS in the cloud, isolated Apple Silicon desktops for parallel agent runs" width="100%">
        </a>
      </td>
      <td align="center" valign="top" width="33.33%">
        <a href="#cua-live">
          <img src="img/card-cua-live.webp" alt="Cua Live: voice and vision for your Mac, talk or type from desktop or phone while your agent works live" width="100%">
        </a>
      </td>
      <td align="center" valign="top" width="33.33%">
        <a href="#cua-driver">
          <img src="img/card-cua-driver.webp" alt="Cua Driver: give your agent desktop tools on macOS, Windows, and Linux" width="100%">
        </a>
      </td>
    </tr>
    <tr>
      <td align="center" valign="top" width="33.33%">
        <a href="#lume">
          <img src="img/card-cua-lume.webp" alt="Lume: local macOS and Linux VMs on Apple Silicon" width="100%">
        </a>
      </td>
      <td align="center" valign="top" width="33.33%">
        <a href="https://cua.ai/spaces">
          <img src="img/card-cua-spaces.webp" alt="Cua Spaces: full desktops on machines you own, free bring-your-own-computer desktop app" width="100%">
        </a>
      </td>
      <td align="center" valign="top" width="33.33%">
        <a href="#cua-bench">
          <img src="img/card-cua-bench.webp" alt="Cua Bench: build tasks, evaluate agents, and export trajectories" width="100%">
        </a>
      </td>
    </tr>
  </table>
</div>

- **Cua Cloud:** [Run Dedicated macOS environments on dedicated Apple silicon](https://cua.ai/cloud).
- **Cua Live:** [Talk or type from your Mac or phone while your agent works live](#cua-live).
- **Cua Driver:** [Operate Calculator and verify its result](https://cua.ai/docs/cua-driver/quickstart).
- **Lume:** [Create a Tahoe VM and connect over SSH](https://cua.ai/docs/lume/quickstart).
- **Cua Spaces:** [Run the free desktop app on computers you own](https://cua.ai/spaces) ([quickstart](https://cua.ai/docs/spaces/quickstart)).
- **Cua Bench:** [Create and verify a simulated task](https://cua.ai/docs/cua-bench/quickstart).
- **Cua SDK and CLI:** [Install `cua` and create a local sandbox](#cua-sdk-and-cli).
- **CUA-S1:** [Explore small, specialized models for computer-use decisions](#cua-s1).

Bring your own agent and model, or explore CUA-S1 for specialized decisions. Cua provides the computer and automation tools. [Computer-Use 2.0](https://cua.ai/docs/cua-driver/concepts/how-cua-driver-works) describes an agent moving between code, APIs, and graphical interfaces within the same task.

---

## Cua Driver

Open-source (MIT) native GUI and browser automation for any agent. Give your agent tools to inspect and operate native desktop apps and browsers on macOS, Windows, and Linux through the CLI, MCP, or typed SDKs. Background delivery lets agents work without moving your pointer or taking focus when the app and platform support it; see [platform support](https://cua.ai/docs/cua-driver/concepts/platform-support) for the boundaries.

**macOS / Linux**

```sh
/bin/bash -c "$(curl -fsSL https://cua.ai/driver/install.sh)"
```

**Windows (PowerShell)**

```powershell
irm https://cua.ai/driver/install.ps1 | iex
```

**Your first result:** connect your agent, ask it to compute 6 × 7 in Calculator, and have it verify that the app displays 42. The tutorial covers platform setup, permissions, and agent connection.

**[Drive your first app](https://cua.ai/docs/cua-driver/quickstart)** | **[Installation](https://cua.ai/docs/cua-driver/quickstart)** | **[CLI Reference](https://cua.ai/docs/cua-driver/reference/cli)** | **[Scale on Cua Cloud](https://cua.ai/cloud)**

Using a coding agent, MCP client, or custom harness? [Find your integration](https://cua.ai/docs/cua-driver/guides/connect-your-agent). Cua Driver is standalone: it needs no Cua Spaces and no separate desktop environment. Ready to run many agents in parallel without tying up your own Mac? Point the same `cua-driver` MCP workflow at remote macOS desktops on [Cua Cloud](#cua-cloud). Source documentation and architecture notes live in [`libs/cua-driver/README.md`](libs/cua-driver/README.md).

### See Cua Driver in action

Two Cua Driver sessions select cells in LibreOffice Calc and objects in Inkscape on an Omarchy desktop while a terminal stays in the foreground. Watch the 50-second demo.

https://github.com/user-attachments/assets/b4e5517c-d2db-4758-b4cf-07131b0753b2

---

## Cua Cloud

**Dedicated macOS environments on dedicated Apple silicon, built for scale.**

Run desktop or headless macOS environments managed for you by Cua, with no other customer on your pool. Each run starts from your clean macOS image and resets before the next run.

- **Same Cua Driver tool schema.** Every Cua Cloud macOS desktop runs `cua-driver` inside it and exposes the identical `cua-driver` MCP tool schema over remote MCP, alongside Terminal and SSH access. Replay the prompts, scripts, and skills you built locally without rewriting them.
- **Built for parallel workloads.** Run coding agents, evaluation suites, reinforcement-learning rollouts, computer-use fleets, and Xcode or Swift CI jobs side by side.
- **Dedicated pools.** Choose a Day Pass (24-hour minimum), monthly pools, or an enterprise plan on dedicated Apple silicon.

When you outgrow a single Mac, the Cua Cloud preview CLI and remote MCP let you provision parallel environments (for example, `cua create --count 20`) and target each desktop with your existing `cua-driver` tools.

**[Explore Cua Cloud](https://cua.ai/cloud)** | **[Request access](https://cua.ai/cloud#access)**

---

## Cua Live

**Voice and vision for your Mac.**

Cua Live is a voice-and-vision desktop assistant for macOS. Talk or type from your Mac or phone while your agent works live on your computer, so you can give instructions and follow along in real time.

**[Join the waitlist](https://cua.ai/cloud#access)**

---

## Cua Spaces

**Free bring-your-own-computer desktop app** (maintenance mode). Run full desktops on computers you already own, shared by your team and its agents.

<p><a href="https://cua.ai/spaces"><img src="img/card-cua-spaces-wide.webp" alt="Cua Spaces: full desktops for your agents. macOS and Linux Spaces on computers you own." width="720"></a></p>

Cua Spaces is a desktop app for giving your agents full desktops on hardware you run yourself. Each desktop is a Space: a local macOS desktop on your Mac, or a Linux or Omarchy image. Spaces run on your Mac, on other computers you own, and in [your own cloud account](https://cua.ai/docs/cua-sdk/guides/local-runtimes#your-own-cloud) (AWS, Google Cloud, or Modal), and the app keeps them in your menu bar and notch. For managed, parallel macOS environments on dedicated Apple silicon, use [Cua Cloud](#cua-cloud).

- **Teleport.** Move a signed-in app, such as Chrome or Slack, into a Space and it opens there still signed in. Your sessions stay in the Cua Keyvault, encrypted on your Mac, and reach a Space only after you approve.
- **Multiplayer.** You and your agents work on the same desktop, each with your own cursor. Step in to make a choice, then hand the desktop back.
- **Agent-ready images.** Spaces images ship with [cua-spacesd](libs/cua-spacesd/README.md), so agents get processes, files, screenshots, and input as soon as a Space starts.

https://github.com/user-attachments/assets/a2ccc86b-10d0-48c0-bee6-7ae652ba1c59

**Install on macOS 26 or later**

```sh
curl -fsSL https://cua.ai/install.sh | sh
```

On macOS the installer selects the Cua Spaces app by default and adds the `cua` CLI. You can also download the signed `.dmg` or `.pkg` from the latest [Cua Spaces release](https://github.com/trycua/cua/releases?q=cua-spaces-v).

Cua Spaces is free to use on your own computers and is in maintenance mode (no new feature development). See [pricing](https://cua.ai/pricing) for hosted relay limits. The app is source-available under [FSL-1.1-MIT](#licensing).

**[Cua Spaces](https://cua.ai/spaces)** | **[Quickstart](https://cua.ai/docs/spaces/quickstart)** | **[Teleport an app](https://cua.ai/docs/spaces/guides/teleport-an-app)** | **[Share a Space](https://cua.ai/docs/spaces/guides/share-a-space)** | **[Host Spaces on a spare Mac (relay, Tailscale or SSH)](https://cua.ai/docs/spaces/guides/add-a-computer#use-a-spare-mac-to-host-spaces)** | **[Your own cloud](https://cua.ai/docs/cua-sdk/guides/local-runtimes#your-own-cloud)** | **[App source](apps/cua-spaces-macos/README.md)**

---

## Lume

Create and manage local macOS and Linux VMs on Apple Silicon using Apple's Virtualization.Framework.

```bash
/bin/bash -c "$(curl -fsSL https://cua.ai/lume/install.sh)"
```

**Your first result:** create a vanilla macOS Tahoe VM from an Apple restore image, start it, and connect over SSH. The tutorial uses the Lume CLI directly and explains the unattended setup defaults.

**[Create your first Lume VM](https://cua.ai/docs/lume/quickstart)** | **[Installation](https://cua.ai/docs/lume/quickstart)** | **[CLI reference](https://cua.ai/docs/lume/reference/cli)**

---

## Cua SDK and CLI

One SDK and one `cua` command for local VMs and containers, and for any computer that runs [cua-spacesd](libs/cua-spacesd/README.md).

**macOS / Linux**

```sh
curl -fsSL https://cua.ai/install.sh | sh
```

**Windows (PowerShell)**

```powershell
irm https://cua.ai/install.ps1 | iex
```

In a terminal the script first says what Cua Spaces is. The command-line tools (the `cua` program) are always installed; you choose whether to add the Cua Spaces app (on by default) and Cua Driver, which lets AI agents use your apps while you keep working (off by default). It then runs `cua auth login`, which signs you in and offers to set up your AI coding agents (Claude Code, Codex, Cursor, and others). The app asks on its first run whether your other devices may use this computer. Add Cua Driver with `sh -s -- --select cua-driver`, or skip the choice with `--only cua-driver`. See [the installer options](scripts/install/README.md).

```sh
cua sb create ubuntu --name dev          # a gVisor container, set up on first use
cua sb exec dev uname -a
cua sb screenshot dev
cua sb rm dev
```

The same sandbox from Python:

```python
from cua_sandbox import Image, Sandbox

async with Sandbox.ephemeral(Image.linux(), local=True) as sb:
    print((await sb.shell.run("uname -a")).stdout)
```

- **SDK:** the same API in Python (`pip install cua`), TypeScript (`@trycua/cua`) and Rust (`cua-sdk`), running embedded in your process or through a shared `cua daemon`. Swift and Kotlin bindings are not yet released.
- **Sandboxes need no agent inside.** Readiness comes from the runtime and optional port probes. Images that ship cua-spacesd (port 3211) add processes, files, screenshots, input through cua-driver, and low-latency video and audio streaming. There is no agent layer in the SDK either: drive sandboxes from your own harness ([guide](https://cua.ai/docs/cua-sdk/guides/own-harness)).
- **Your own computers.** `cua host setup` makes this computer reachable through the cua.ai relay with no port forwarding.

**[SDK README](libs/cua/README.md)** | **[Quickstart](https://cua.ai/docs/cua-sdk/quickstart)** | **[CLI reference](https://cua.ai/docs/cua-cli/reference/cli)** | **[Sandbox SDK reference](https://cua.ai/docs/cua-sdk/reference/sandbox)**

---

## CUA-S1

CUA-S1 is our family of small, specialized System 1 models for computer use. We use "System 1" as an engineering analogy for fast, bounded decisions, such as choosing which value belongs in a field or whether to leave an element alone. It is not a strict classification of model architectures or a replacement for a general-purpose agent's planning and reasoning.

The first research profile focuses on forms: scoring decisions from structured interface elements and document values rather than generating a response token by token. Application code orders the actions, and the optional Cua Driver integration handles execution with explicit action boundaries.

The project includes Python model code, synthetic-data generation, training, and evaluation. The GitHub component is an early, source-only research release; model weights are hosted separately on Hugging Face. The source is MIT-licensed. Check each model and dataset card for its scope, limitations, and artifact-specific license.

**[Explore CUA-S1](libs/cua-s1)** | **[Model card](libs/cua-s1/MODEL_CARD.md)** | **[Safety and deployment guidance](libs/cua-s1/SECURITY.md)**

**CUA-S1-FORMS on Hugging Face:** **[Model weights](https://huggingface.co/cua-ai/cua-s1-forms)** | **[Dataset](https://huggingface.co/datasets/cua-ai/cua-s1-forms)**

### Related external benchmarks

The following independent benchmark is related to Cua's computer-use evaluation scope but is not part of Cua Bench and is not integrated with or supported by Cua:

* **[ClawBench](https://github.com/TIGER-AI-Lab/ClawBench)** — [paper](https://arxiv.org/abs/2604.08523) and [project page](https://claw-bench.com/). It evaluates web and computer-use agents on 283 tasks across 163 live platforms with isolated browser sessions, request-level outcome checks, and recorded action, screenshot, network, and message traces. See the project's own [runner and setup instructions](https://github.com/TIGER-AI-Lab/ClawBench#readme); task definitions are available on [Hugging Face](https://huggingface.co/datasets/NAIL-Group/ClawBench) and mirrored at [TIGER-Lab/ClawBench](https://huggingface.co/datasets/TIGER-Lab/ClawBench).

---

## Cua Bench

Build computer-use tasks, evaluate agents, and export trajectories for training. Start with a simulated task that requires no VM, Docker, or model API key.

With Python 3.12 or 3.13 and [uv](https://docs.astral.sh/uv/) installed:

```bash
uv tool install 'cua-bench[browser]'
uv tool run --from 'cua-bench[browser]' playwright install chromium
```

**Your first result:** create a small task, run its reference solution, and verify that its evaluator reports a reward of `1.0`. Then try the same task yourself.

**[Build your first task](https://cua.ai/docs/cua-bench/quickstart)** | **[What is Cua-Bench?](https://cua.ai/docs/cua-bench)** | **[CLI reference](https://cua.ai/docs/cua-bench/reference/cli)** | **[Partner with us](https://cuabench.ai/)**

---

## Packages

| Package                                                 | Description                                                                          |
| ------------------------------------------------------- | ------------------------------------------------------------------------------------ |
| [cua-driver](libs/cua-driver/README.md)                 | Background computer-use agent for macOS, Windows, and Linux                          |
| [cua SDK and CLI](libs/cua/README.md)                   | Rust core and the `cua` command: sandboxes, local runtimes, images, Spaces           |
| [cua (Python)](libs/cua/python/README.md)               | The cua SDK for Python (`pip install cua`)                                           |
| [@trycua/cua](libs/cua/typescript/README.md)            | The cua SDK for Node and the browser, plus `@trycua/cua/spaces`                      |
| [Cua (Swift)](libs/cua/swift/README.md)                 | The cua SDK for Swift (SwiftPM, XCFramework; not yet released)                       |
| [cua-sandbox](libs/python/cua-sandbox/README.md)        | High-level Python `Sandbox`/`Image`/`Pool` API, a thin wrapper over the cua SDK      |
| [cua-spacesd](libs/cua-spacesd/README.md)         | In-sandbox daemon on port 3211: processes, files, desktop, streaming (gRPC)          |
| [Cua Spaces for macOS](apps/cua-spaces-macos/README.md) | The Spaces app on macOS: menu bar and notch, live streams, teleport, agent threads   |
| [Cua Spaces core](apps/cua-spaces/README.md)            | The shared Spaces app core, and the Tauri app for Linux and Windows                  |
| [cua-bench](libs/cua-bench/README.md)                   | Benchmarks and RL environments for computer-use                                      |
| [lume](https://cua.ai/docs/lume/reference/cli) | macOS/Linux VM management on Apple Silicon                                          |

### Deprecated packages

Cua no longer maintains these. They will not receive updates or fixes, their CI/CD is switched off, and existing releases and image tags stay on npm, PyPI and Docker Hub. See [Migrate from deprecated packages](https://cua.ai/docs/cua-sdk/guides/cua-cloud-ended#deprecated-packages).

| Package                                                  | Registry | Use instead                                                                                                                                      |
| -------------------------------------------------------- | -------- | ------------------------------------------------------------------------------------------------------------------------------------------------ |
| [cuabot](libs/cuabot/README.md)                          | npm      | **Do not run it:** it has known security issues. Stop it and uninstall it ([how](libs/cuabot/README.md)), then use Cua Driver or the `cua` CLI. |
| `cua-computer`                                           | PyPI     | The [`cua` SDK](#cua-sdk-and-cli) for sandboxes, [Cua Driver](#cua-driver) for the computer you are on                                           |
| `cua-computer-server`                                    | PyPI     | Images that ship [cua-spacesd](libs/cua-spacesd/README.md), or [Cua Driver](#cua-driver)                                                         |
| `cua-agent`                                              | PyPI     | A coding agent with the [Cua Driver MCP](https://cua.ai/docs/cua-driver/guides/connect-your-agent), or `sandbox.agents()` in the `cua` SDK       |
| [cua-som](libs/python/som/README.md)                     | PyPI     | [Cua Driver](#cua-driver)                                                                                                                        |
| [cua-core](libs/python/core/README.md) | PyPI | [Cua Driver](#cua-driver) or the [`cua` SDK](#cua-sdk-and-cli); [cua-bench](libs/cua-bench/README.md) still uses the last release |
| [cua-bench-ui](libs/python/bench-ui/README.md) | PyPI | Nothing: only [cua-bench](libs/cua-bench/README.md) uses it, at its last release |
| [cua-sandbox-apps](libs/python/cua-sandbox-apps/README.md) | PyPI | The [`cua` SDK](#cua-sdk-and-cli) |
| [@trycua/core](libs/typescript/core/README.md), `@trycua/playground` | npm | [`@trycua/cua`](libs/cua/typescript/README.md) |
| [lumier](libs/lumier/README.md) | Docker Hub | [Lume](https://cua.ai/docs/lume/reference/cli), or a sandbox from the [`cua` SDK](#cua-sdk-and-cli) |
| [xfce](libs/xfce/README.md), [xfce-cua](libs/xfce-cua/README.md), [kasm](libs/kasm/README.md), [qemu-docker](libs/qemu-docker/README.md) images | Docker Hub | The images in [libs/images](libs/images/README.md) (`ghcr.io/trycua/linux`, `windows`, `macos`) through the [`cua` SDK](#cua-sdk-and-cli) |

---

## Resources

- [Documentation](https://cua.ai/docs): guides, examples, and API reference
- [Blog](https://cua.ai/blog): tutorials, updates, and research
- [Discord](https://discord.com/invite/mVnXXpdE85): community support and discussions
- [GitHub Issues](https://github.com/trycua/cua/issues): bug reports and feature requests
- [Security](.github/SECURITY.md): private vulnerability reporting

## Citation

If Cua supports your research, please cite the software:

```bibtex
@software{cua2025,
  author  = {{Cua AI, Inc.}},
  title   = {Cua},
  year    = {2025},
  url     = {https://github.com/trycua/cua},
  license = {MIT}
}
```

For reproducibility, include the Cua release or commit used in your experiments. Citation metadata is also available in [`CITATION.cff`](CITATION.cff).

## Contributing

We welcome contributions. See our [Contributing Guidelines](.github/CONTRIBUTING.md) for details.

## Licensing

Everything outside Cua Spaces and Cua Driver Bench is MIT-licensed ([LICENSE](LICENSE.md)): the cua SDK and its Python, TypeScript, Swift and Kotlin packages, the `cua` command and `cua daemon`, Cua Driver, Lume and the rest of this repository unless a directory says otherwise.
Cua Spaces is source-available under [FSL-1.1-MIT](https://fsl.software): the Spaces apps, cua-spacesd, the Cua Keyvault, teleport, Cua Volume (`cua-volume`) and the streaming client, codecs and viewers. The streaming wire protocol stays MIT. It is free to use, self-host and build on, with no competing hosted service, and each release becomes MIT two years after it ships.
Cua Driver Bench (`libs/cua-driver-bench`) is under the same [FSL-1.1-MIT](libs/cua-driver-bench/LICENSE); versions published before 11 Oct 2026 (#4973, #4978) were MIT.
The MIT parts never depend on the FSL parts. Some subdirectories carry their own licence; [LICENSING.md](legal/LICENSING.md) lists each one and how the two fit together.
Offering Spaces, or Cua Driver Bench, as a hosted or managed service? See [COMMERCIAL.md](legal/COMMERCIAL.md). For use of our names and logo, see [TRADEMARKS.md](legal/TRADEMARKS.md).

Third-party components have their own licenses:

- [Kasm](libs/kasm/LICENSE) (MIT)
- [`cua-som`](libs/python/som) is an optional package licensed under
  AGPL-3.0-or-later. Its Ultralytics dependency retains its own license; inspect
  the resolved dependency version and its notices before redistribution.
- The Microsoft OmniParser repository [states
  CC-BY-4.0](https://github.com/microsoft/OmniParser/blob/master/LICENSE) for its
  repository content. Model files downloaded from the separate OmniParser model
  repository are distinct artifacts; verify the terms published with the exact
  model revision before redistributing them.
- The optional `cua-perception` extension is installed separately from the MIT
  Cua Driver, from the signed assets of a `cua-perception-v<version>` GitHub
  release. Each release combines an AGPL-3.0-only OmniParser model artifact,
  Apache-2.0 PP-OCR model artifacts, and a separately packaged ONNX Runtime.
  The extension is not MIT licensed. Redistributing it, or offering it
  to users over a network, can trigger AGPL-3.0 source obligations. Cua does
  not relicense the detector and cannot grant other terms for it. Read the
  [perception third-party notices and precautions](libs/cua-driver/docs/perception-third-party-notices.md)
  before you install, redistribute, or host an extension artifact.

## Trademarks

Apple, macOS, Ubuntu, Canonical, and Microsoft are trademarks of their respective owners. This project is not affiliated with or endorsed by these companies.

---

## Sponsors

<div align="center">

Thank you to all our [GitHub Sponsors](https://github.com/sponsors/trycua).

|                                                         [CodeRabbit](https://github.com/coderabbitai)                                                         |
| :-----------------------------------------------------------------------------------------------------------------------------------------------------------: |
| <a href="https://github.com/coderabbitai"><img src="https://avatars.githubusercontent.com/u/132028505?s=128&v=4" alt="CodeRabbit" width="64" height="64"></a> |

</div>
