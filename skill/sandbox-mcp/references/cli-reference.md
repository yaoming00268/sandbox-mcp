# `sandbox-mcp` CLI & Localhost Daemon Reference (v0.2.2)

Stateful CLI subcommands automatically start and talk to a lightweight localhost TCP daemon (`127.0.0.1`, default port `17892`, fallback ephemeral) whose connection info and random bearer token live at `%LOCALAPPDATA%\Temp\sandbox_mcp\daemon.json`.

## 1. Server, Daemon & Utility Commands

```powershell
# MCP stdio server (default when invoked with no args)
sandbox-mcp.exe mcp
sandbox-mcp.exe mcp --connect-daemon   # share sandboxes with CLI daemon

# Daemon lifecycle
sandbox-mcp.exe daemon start [--port 17892]
sandbox-mcp.exe daemon status
sandbox-mcp.exe daemon stop

# Diagnostics & one-shot execution
sandbox-mcp.exe --version
sandbox-mcp.exe --help
sandbox-mcp.exe status
sandbox-mcp.exe selftest               # hidden desktop + CUA + parallel isolation test
sandbox-mcp.exe run --mode offscreen --project demo --no-win-fonts --dpi 1.25 --software-render -- pytest -q
# Opt out of default audio muting only when explicitly needed:
sandbox-mcp.exe create --name media --mode desktop --unmute-audio
```

## 2. Multi-Sandbox Lifecycle & Parallel Execution

```powershell
# Create project-scoped sandboxes
sandbox-mcp.exe create --name a1 --project proj-alpha --tag ci --mode offscreen
sandbox-mcp.exe create --name ui --project proj-beta --mode desktop --reuse --software-render

# Filter active sandboxes
sandbox-mcp.exe list --project proj-alpha
sandbox-mcp.exe list --tag ci --mode offscreen

# Execute inside a specific sandbox (accepts id, project/name, or unique name)
sandbox-mcp.exe exec proj-alpha/a1 --timeout-ms 60000 -- cmd /c "echo %SANDBOX_MCP_PROJECT%"

# Run multiple isolated sandboxes in parallel
sandbox-mcp.exe parallel-run --max-concurrency 4 `
  --task "proj-alpha::cmd /c echo alpha_ok" `
  --task "proj-beta::cmd /c echo beta_ok"

# Run from JSON spec file
sandbox-mcp.exe parallel-run --file tasks.json --max-concurrency 4 --fail-fast

# Destroy by id, multiple ids, project, or all
sandbox-mcp.exe destroy proj-alpha/a1
sandbox-mcp.exe destroy --project proj-alpha
sandbox-mcp.exe destroy --all [--keep-files]
```

## 3. Computer Use Commands

```powershell
# Launch persistent GUI on hidden desktop
sandbox-mcp.exe launch proj-beta/ui --wait-window-ms 5000 -- myapp.exe

# Windows & zero-interference window management
sandbox-mcp.exe windows proj-beta/ui [--include-hidden]
sandbox-mcp.exe window proj-beta/ui resize --w 1280 --h 720
sandbox-mcp.exe window proj-beta/ui move --x 40 --y 40
sandbox-mcp.exe window proj-beta/ui focus --title "Main"
sandbox-mcp.exe window proj-beta/ui info
sandbox-mcp.exe window proj-beta/ui read-text --hwnd 123456
sandbox-mcp.exe window proj-beta/ui close

# Capture & Set-of-Marks inspection (built-in window / fullscreen / region modes)
sandbox-mcp.exe scan-ui proj-beta/ui --out som.png
sandbox-mcp.exe capture window --sandbox proj-beta/ui --client-only --out win.png
sandbox-mcp.exe capture fullscreen --sandbox proj-beta/ui --grid-norm --show-cursor --out full.png
sandbox-mcp.exe capture region --sandbox proj-beta/ui --rect 100,80,640,480 --relative-to screen --out reg.png
# Inside a sandbox (zero daemon, direct current-desktop capture via prepended PATH shim):
sandbox-capture window --client-only --out "%SANDBOX_MCP_SHOTS%\win.png"
sandbox-capture fullscreen --out "%SANDBOX_MCP_SHOTS%\full.png"
sandbox-capture region --rect 100,80,640,480 --out "%SANDBOX_MCP_SHOTS%\reg.png"
sandbox-mcp.exe screenshot proj-beta/ui --scope desktop --grid-norm --show-cursor --out desk.png
sandbox-mcp.exe screenshot proj-beta/ui --crop 0,0,800,600 --downscale 1.5 --out crop.png

# Mouse & keyboard
sandbox-mcp.exe mouse proj-beta/ui click --x 500 --y 320 --coord normalized_1000
sandbox-mcp.exe mouse proj-beta/ui triple_click --tag 2
sandbox-mcp.exe mouse proj-beta/ui hover --x 400 --y 200 --dwell-ms 300
sandbox-mcp.exe mouse proj-beta/ui drag --x 100 --y 100 --to-x 300 --to-y 250 --button left --steps 10
sandbox-mcp.exe mouse proj-beta/ui scroll --direction down --clicks 3
sandbox-mcp.exe keyboard proj-beta/ui type --tag 2 --text "中文测试" --clear-first --char-delay-ms 10
sandbox-mcp.exe keyboard proj-beta/ui key --key enter --repeat 1
sandbox-mcp.exe keyboard proj-beta/ui hotkey --hotkey ctrl+shift+s

# Smart wait, virtual clipboard & unified Computer Use
sandbox-mcp.exe wait proj-beta/ui window --title "Ready" --timeout-ms 5000
sandbox-mcp.exe wait proj-beta/ui visual_change --threshold 0.02 --timeout-ms 5000
sandbox-mcp.exe wait proj-beta/ui idle --stable 3 --timeout-ms 5000
sandbox-mcp.exe clipboard proj-beta/ui set --text "token_123"
sandbox-mcp.exe clipboard proj-beta/ui paste --tag 2
sandbox-mcp.exe computer-use proj-beta/ui --json '{"action":"click","x":500,"y":500,"grid":true}' --out obs.png
sandbox-mcp.exe batch proj-beta/ui --file steps.json --downscale 1.5
```

## 4. Sandbox-Confined Files & Processes

```powershell
sandbox-mcp.exe file proj-alpha/a1 list --path shots
sandbox-mcp.exe file proj-alpha/a1 write --path drop/in.txt --content "hello"
sandbox-mcp.exe file proj-alpha/a1 read --path drop/in.txt
sandbox-mcp.exe process proj-alpha/a1 stats
sandbox-mcp.exe process proj-alpha/a1 kill --pid 1234
sandbox-mcp.exe process proj-alpha/a1 kill-all
```
