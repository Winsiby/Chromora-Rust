#requires -Version 7.2
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidatePattern('^\d+\.\d+\.\d+(-test-[0-9a-f]{7})?$')]
    [string] $Version,
    [string] $IsccPath,
    [switch] $SmokeTest
)
$ErrorActionPreference = 'Stop'
if (-not $IsWindows) { throw 'The Windows installer must be built on Windows.' }
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$dist = Join-Path $root 'dist'
$name = "Chromora-$Version-Windows-x64"
$stage = Join-Path $dist $name
$portable = Join-Path $dist "$name-Portable.zip"
$numeric = $Version.Split('-')[0]
$spec = Join-Path $PSScriptRoot 'installer/Chromora.iss'
$pwsh = Join-Path $PSHOME 'pwsh.exe'

if (-not $IsccPath) {
    $IsccPath = (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source
    if (-not $IsccPath) {
        $IsccPath = Join-Path (${env:ProgramFiles(x86)}) 'Inno Setup 6/ISCC.exe'
    }
}
if (-not (Test-Path -LiteralPath $IsccPath -PathType Leaf)) { throw "ISCC.exe not found: $IsccPath" }

& $pwsh -NoProfile -File (Join-Path $PSScriptRoot 'package-portable.ps1') -Version $Version
if ($LASTEXITCODE -ne 0) { throw 'The verified Windows payload could not be built.' }
if (-not (Test-Path -LiteralPath $portable -PathType Leaf)) { throw 'Missing verified portable payload.' }

$setup = Join-Path $dist "FrameDye-$Version-Windows-x64-Setup.exe"
if (Test-Path -LiteralPath $setup) { throw "Refusing to overwrite an existing installer: $setup" }
& $IsccPath "/DStagePath=$stage" "/DVersionName=$Version" "/DNumericVersion=$numeric" "/DInstallerOutput=$dist" $spec
if ($LASTEXITCODE -ne 0 -or -not (Test-Path -LiteralPath $setup -PathType Leaf)) {
    throw 'Inno Setup did not produce an installer.'
}

if ($SmokeTest) {
    # Install into a unique scratch directory; never run this smoke test on an existing install.
    $installedKeys = @(
        'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\{DB07078D-A35B-4D71-8E4A-03614498302E}_is1',
        'HKCU:\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\{DB07078D-A35B-4D71-8E4A-03614498302E}_is1'
    )
    if ($installedKeys.Where({ Test-Path -LiteralPath $_ }).Count -gt 0) {
        throw 'Use -SmokeTest only in a clean Windows environment with no Chromora installer registration.'
    }
    $smoke = Join-Path ([System.IO.Path]::GetTempPath()) ('Chromora-Setup-Smoke-' + [Guid]::NewGuid().ToString('N'))
    $testApp = (Join-Path $smoke 'app')
    $testData = (Join-Path $smoke 'user-data')
    $oldRoot = $env:CHROMORA_DATA_ROOT
    New-Item -ItemType Directory -Path $testData -Force | Out-Null
    $sentinel = Join-Path $testData 'keep.txt'
    $sentinelValue = 'Chromora installer must not delete project data'
    Set-Content -LiteralPath $sentinel -Value $sentinelValue
    try {
        $env:CHROMORA_DATA_ROOT = $testData
        $install = Start-Process -FilePath $setup -ArgumentList @('/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART','/NOICONS',"/DIR=`"$testApp`"") -Wait -PassThru
        if ($install.ExitCode -ne 0) { throw "Setup smoke test failed: $($install.ExitCode)" }
        $exe = Join-Path $testApp 'chromora.exe'
        $cli = Join-Path $testApp 'photo_control.exe'
        if ((Get-FileHash -LiteralPath $exe).Hash -ne (Get-FileHash -LiteralPath (Join-Path $stage 'chromora.exe')).Hash) {
            throw 'Installed executable does not match the newly built executable.'
        }
        $result = & $cli --help 2>&1
        if ($LASTEXITCODE -ne 0 -or ($result -join [Environment]::NewLine) -notmatch 'photo_control') { throw 'Installed control CLI failed to start.' }
        $uninstaller = Get-ChildItem -LiteralPath $testApp -Filter 'unins*.exe' -File | Select-Object -First 1
        if (-not $uninstaller) { throw 'Setup did not install an uninstaller.' }
        $uninstall = Start-Process -FilePath $uninstaller.FullName -ArgumentList @('/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART') -Wait -PassThru
        if ($uninstall.ExitCode -ne 0 -or (Test-Path -LiteralPath $exe) -or (Get-Content -LiteralPath $sentinel -Raw).Trim() -ne $sentinelValue) {
            throw 'Uninstall smoke test did not remove the app and preserve user data.'
        }
    } finally {
        $env:CHROMORA_DATA_ROOT = $oldRoot
        if (Test-Path -LiteralPath $smoke) { Remove-Item -LiteralPath $smoke -Recurse -Force }
    }
}

$sum = (Get-FileHash -LiteralPath $setup -Algorithm SHA256).Hash.ToLowerInvariant()
Set-Content -LiteralPath "$setup.sha256" -Value "$sum *$([IO.Path]::GetFileName($setup))" -Encoding ascii
Write-Host "Installer: $setup"
