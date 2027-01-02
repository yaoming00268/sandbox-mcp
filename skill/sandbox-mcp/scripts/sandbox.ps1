<#
.SYNOPSIS
Thin PowerShell wrapper that resolves and invokes sandbox-mcp.exe (v0.2.0).
.DESCRIPTION
Searches for sandbox-mcp.exe in deterministic order:
1. $env:SANDBOX_MCP_BIN (if set and exists)
2. Script-relative binary paths (same dir, ../bin, ../../target/release, ../../../target/release)
3. Current working directory target\release\sandbox-mcp.exe
4. System PATH
Forwards all arguments verbatim and preserves $LASTEXITCODE.
#>
$ErrorActionPreference = 'Stop'

function Resolve-SandboxMcpExe {
    if ($env:SANDBOX_MCP_BIN -and (Test-Path -LiteralPath $env:SANDBOX_MCP_BIN)) {
        return (Resolve-Path -LiteralPath $env:SANDBOX_MCP_BIN).Path
    }

    $candidates = @(
        (Join-Path $PSScriptRoot 'sandbox-mcp.exe'),
        (Join-Path $PSScriptRoot '..\sandbox-mcp.exe'),
        (Join-Path $PSScriptRoot '..\..\sandbox-mcp.exe'),
        (Join-Path $PSScriptRoot '..\..\..\target\release\sandbox-mcp.exe'),
        (Join-Path $PSScriptRoot '..\..\target\release\sandbox-mcp.exe'),
        (Join-Path (Get-Location).Path 'target\release\sandbox-mcp.exe'),
        'G:\xiaogongjv\sandbox-mcp\target\release\sandbox-mcp.exe'
    )

    foreach ($cand in $candidates) {
        if (Test-Path -LiteralPath $cand) {
            return (Resolve-Path -LiteralPath $cand).Path
        }
    }

    $cmd = Get-Command 'sandbox-mcp.exe' -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }

    throw "sandbox-mcp.exe not found. Set SANDBOX_MCP_BIN or run install.ps1 first."
}

$exe = Resolve-SandboxMcpExe
& $exe @args
exit $LASTEXITCODE
