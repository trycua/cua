Codex CLI 0.147.0 on a Linux XFCE Space (Ubuntu 24.04 arm64, Xvfb 1920x1080), foreground, one trial per
`xfce_session.py` run with `launch/xfce/agent-codex.sh`. Builds: before = origin/main cb9173efb4, after = the
branch head; `after-standard` = the after build with `CUA_DRIVER_MCP_CLIENT_PROFILE=standard`. Models are
`gpt-5.6-sol` and `gpt-5.6-terra` (the 0.147.0 catalog of the ChatGPT account refused gpt-6.1-sol/terra).
`results.json` has every trial; `analysis.txt` is the table (`imgSEEN` = image blocks Codex forwards to the model,
counted as image results with no structuredContent). n is small: 5 on MB-10/MB-11, 3 elsewhere, 3 for the control.
