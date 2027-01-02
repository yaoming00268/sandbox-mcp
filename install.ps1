<#
.SYNOPSIS
Installs the sandbox-mcp v0.2.0 skill package and optionally registers the MCP server.
.PARAMETER SkillDest
Target Antigravity/Gemini skills folder (default: $HOME\.gemini\config\skills\sandbox-mcp).
.PARAMETER RegisterMcp
If set, inserts/updates `sandbox-mcp` inside $HOME\.gemini\config\mcp_config.json.
.PARAMETER ConnectDaemon
If set together with -RegisterMcp, passes `--connect-daemon` so MCP shares sandboxes with CLI.
#>
param(
    [string]$SkillDest = (Join-Path $HOME '.gemini\config\skills\sandbox-mcp'),
    [switch]$RegisterMcp,
    [switch]$ConnectDaemon
)

$ErrorActionPreference = 'Stop'
$RepoRoot = $PSScriptRoot
$SkillSrc = Join-Path $RepoRoot 'skill\sandbox-mcp'

if (-not (Test-Path -LiteralPath $SkillSrc)) {
    throw "Skill source directory not found: $SkillSrc"
}

Write-Host "[1/3] Installing skill to $SkillDest ..."
New-Item -ItemType Directory -Force -Path $SkillDest | Out-Null
Copy-Item -Path (Join-Path $SkillSrc '*') -Destination $SkillDest -Recurse -Force

# Locate binary
$ExeCandidates = @(
    (Join-Path $RepoRoot 'sandbox-mcp.exe'),
    (Join-Path $RepoRoot 'target\release\sandbox-mcp.exe')
)
$ExePath = $ExeCandidates | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1

if ($ExePath) {
    Write-Host "[2/3] Found binary: $ExePath"
    $ver = & $ExePath --version
    Write-Host "      Version: $ver"
} else {
    Write-Warning "[2/3] sandbox-mcp.exe not found yet. Build with: cargo build --workspace --release --offline"
}

if ($RegisterMcp) {
    if (-not $ExePath) {
        throw "Cannot register MCP without a built sandbox-mcp.exe."
    }
    $McpCfgPath = Join-Path $HOME '.gemini\config\mcp_config.json'
    New-Item -ItemType Directory -Force -Path (Split-Path $McpCfgPath -Parent) | Out-Null
    $cfg = if (Test-Path -LiteralPath $McpCfgPath) {
        Get-Content -LiteralPath $McpCfgPath -Raw | ConvertFrom-Json
    } else {
        [pscustomobject]@{ mcpServers = [pscustomobject]@{} }
    }
    if (-not $cfg.mcpServers) {
        $cfg | Add-Member -NotePropertyName 'mcpServers' -NotePropertyValue ([pscustomobject]@{})
    }
    $mcpArgs = @('mcp')
    if ($ConnectDaemon) { $mcpArgs += '--connect-daemon' }
    $entry = [pscustomobject]@{
        command = (Resolve-Path -LiteralPath $ExePath).Path
        args    = $mcpArgs
        env     = [pscustomobject]@{ PYTHONUTF8 = '1' }
    }
    if ($cfg.mcpServers.PSObject.Properties['sandbox-mcp']) {
        $cfg.mcpServers.'sandbox-mcp' = $entry
    } else {
        $cfg.mcpServers | Add-Member -NotePropertyName 'sandbox-mcp' -NotePropertyValue $entry
    }
    $cfg | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath $McpCfgPath -Encoding UTF8
    Write-Host "[3/3] Registered 'sandbox-mcp' in $McpCfgPath"
} else {
    Write-Host "[3/3] Skipped MCP registration (pass -RegisterMcp to update mcp_config.json)."
}

Write-Host "Done! Verify with: sandbox-mcp.exe selftest"
