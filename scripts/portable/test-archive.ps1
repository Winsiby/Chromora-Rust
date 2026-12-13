#Requires -Version 5.1
<#
.SYNOPSIS
  Check a trusted Chromora release ZIP and exercise its actual CLI after extraction.
.DESCRIPTION
  Run on the build host and repeat on a clean Windows x64 machine without Rust,
  Python or Visual Studio. Verify the published ZIP hash before running an external
  download: the embedded checksums detect corruption, not a malicious archive.
.EXAMPLE
  powershell -NoProfile -File scripts/portable/test-archive.ps1 -ZipPath .\Chromora.zip
#>
[CmdletBinding()]
param([Parameter(Mandatory = $true)][string]$ZipPath)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
Add-Type -AssemblyName System.IO.Compression.FileSystem

function Test-Manifest([string]$Folder) {
    $manifest = Join-Path $Folder 'SHA256SUMS.txt'
    $hashes = @{}
    foreach ($line in [IO.File]::ReadAllLines($manifest)) {
        if ($line -cnotmatch '^([0-9a-f]{64})  (.+)$' -or $hashes.ContainsKey($Matches[2])) {
            throw "Invalid or duplicate checksum entry: $line"
        }
        $hashes[$Matches[2]] = $Matches[1]
    }
    foreach ($required in @('chromora.exe', 'photo_control.exe', 'libraw.dll',
            'docs/photo-control.md', 'third-party/RUST-DEPENDENCY-NOTICES.txt')) {
        if (-not $hashes.ContainsKey($required)) { throw "Not covered by checksums: $required" }
    }
    foreach ($file in Get-ChildItem -LiteralPath $Folder -Recurse -File -Force) {
        if ($file.FullName -eq $manifest) { continue }
        $name = $file.FullName.Substring($Folder.Length + 1).Replace('\', '/')
        if ((Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash -ne $hashes[$name]) {
            throw "Missing or incorrect checksum: $name"
        }
        $hashes.Remove($name)
    }
    if ($hashes.Count) { throw "Missing files: $($hashes.Keys -join ', ')" }
}

function Invoke-PhotoControl([string]$Arguments, [string]$Payload = '', [int]$ExpectedExit = 0) {
    $process = New-Object System.Diagnostics.Process
    $start = $process.StartInfo
    $start.FileName = $cli
    $start.Arguments = $Arguments
    $start.WorkingDirectory = $scratch
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardInput = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.StandardOutputEncoding = [Text.Encoding]::UTF8
    $start.StandardErrorEncoding = [Text.Encoding]::UTF8
    $start.EnvironmentVariables['CHROMORA_DATA_ROOT'] = Join-Path $scratch 'data'
    # Do not let developer or target/release PATH entries supply the app's DLLs.
    $start.EnvironmentVariables['PATH'] = [Environment]::SystemDirectory
    try {
        if (-not $process.Start()) { throw 'Could not start the packaged photo_control.exe.' }
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        if ($Payload) { $process.StandardInput.WriteLine($Payload) }
        $process.StandardInput.Close()
        if (-not $process.WaitForExit(45000)) {
            $process.Kill()
            $process.WaitForExit()
            throw "CLI timeout: $Arguments"
        }
        if ($process.ExitCode -ne $ExpectedExit) {
            throw "CLI $Arguments exited with $($process.ExitCode): $($stderr.Result) $($stdout.Result)"
        }
        return $stdout.Result
    } finally {
        $process.Dispose()
    }
}

$scratch = Join-Path ([IO.Path]::GetTempPath()) ("Chromora smoke " + [Guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($scratch)
try {
    $unpacked = Join-Path $scratch 'unpacked'
    [IO.Compression.ZipFile]::ExtractToDirectory((Resolve-Path -LiteralPath $ZipPath).Path, $unpacked)
    $roots = @(Get-ChildItem -LiteralPath $unpacked -Force)
    if ($roots.Count -ne 1 -or -not $roots[0].PSIsContainer) { throw 'Expected one package directory.' }
    $folder = $roots[0].FullName
    Test-Manifest $folder
    $cli = Join-Path $folder 'photo_control.exe'
    if ((Invoke-PhotoControl '--help') -notmatch 'photo_control REQUEST\.json') { throw 'CLI help missing.' }

    # Same generated 8x1 RGB ramp as fixtures/exposure_reference_input.png.
    $source = Join-Path $scratch 'input.png'
    [IO.File]::WriteAllBytes($source, [Convert]::FromBase64String(
        'iVBORw0KGgoAAAANSUhEUgAAAAgAAAABCAIAAABsYngUAAAAIUlEQVR4nGNkYGAQUHAQUHBQcHBQUFBQUBBwUOC3l2cAACKpAv+0bc0MAAAAAElFTkSuQmCC'))
    $before = (Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash
    [IO.File]::WriteAllText((Join-Path $scratch 'request.json'),
        '{"source":"input.png","output_dir":"result","variants":[{"name":"demo","adjustments":{"exposure":0.5},"full_export":true}]}')
    $response = (Invoke-PhotoControl 'request.json') | ConvertFrom-Json
    if ($response.success -ne $true -or $response.interface_version -ne 1 -or
            $response.source_sha256 -ne $before -or $response.variants[0].settings.exposure -ne 0.5) {
        throw 'Packaged CLI returned an unexpected v1 result.'
    }
    $outputs = @{}
    foreach ($relative in @('response.json', 'demo/preview.png', 'demo/edit.chromora', 'demo/full.png', 'demo/full.jpg')) {
        $file = Join-Path $scratch "result/$relative"
        if ((Get-Item -LiteralPath $file).Length -le 0) { throw "Empty CLI output: $relative" }
        $outputs[$file] = (Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash
    }
    $again = (Invoke-PhotoControl 'request.json' -ExpectedExit 1) | ConvertFrom-Json
    if ($again.success -ne $false -or $again.error -notmatch 'already exists') { throw 'Reused output accepted.' }
    $outputs[$source] = $before
    foreach ($file in $outputs.Keys) {
        if ((Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash -ne $outputs[$file]) {
            throw "Source or previous output changed: $file"
        }
    }

    $messages = @'
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"portable-smoke","version":"1"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}
'@
    $lines = @((Invoke-PhotoControl 'mcp --stdio' -Payload $messages).Trim() -split '\r?\n')
    if ($lines.Count -ne 2) { throw 'Unexpected data on the MCP stdout stream.' }
    $hello = $lines[0] | ConvertFrom-Json
    $list = $lines[1] | ConvertFrom-Json
    if ($hello.id -ne 1 -or $hello.result.protocolVersion -ne '2025-06-18' -or $list.id -ne 2) {
        throw 'Invalid MCP initialization or tool list.'
    }
    foreach ($action in @('get_context', 'register_reference', 'match_reference', 'get_job', 'cancel_job',
            'patch_draft', 'get_preview', 'apply_draft', 'discard_draft')) {
        if ($list.result.tools.name -cnotcontains "chromora_$action") { throw "Missing MCP tool: $action" }
    }
    Write-Host 'Portable archive passed: all SHA-256 entries, CLI help, v1 export, no overwrite, MCP handshake and tool list.'
} finally {
    Remove-Item -LiteralPath $scratch -Recurse -Force
}
