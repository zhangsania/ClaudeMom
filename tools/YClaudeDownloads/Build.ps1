param([Parameter(Mandatory)][string]$Output, [string]$VerifySite)
$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$out = (New-Item -ItemType Directory -Force -Path $Output).FullName
$compiler = "$env:WINDIR/Microsoft.NET/Framework64/v4.0.30319/csc.exe"
$desktop = '19.39161.7'
$code = '2.1.354'
$base = 'https://download.yueziyue.uk:8443/yclaude'
$release = (Get-Content -Raw -LiteralPath "$repo/scripts/desktop-releases.json" | ConvertFrom-Json -AsHashtable)[$desktop]
$win = $release['win32-x64']
$mac = $release['darwin-arm64']
if ($win.code.version -ne $code -or $win.code.sdk -ne '0.3.354') { throw 'Release pair mismatch' }
@(
    "Desktop $desktop · Windows x64|Claude-$desktop-x64.msix|$base/desktop/$desktop/windows-x64.msix|$($win.bytes)|$($win.sha256)"
    "Desktop $desktop · macOS Universal|Claude-$desktop-macos.zip|$base/desktop/$desktop/macos-universal.zip|$($mac.bytes)|$($mac.sha256)"
    "Code $code · Windows x64|Claude-Code-$code-x64.exe.zst|$base/code/$code/windows-x64.exe.zst|$($win.code.bytes)|$($win.code.sha256)"
) | Set-Content -Encoding utf8NoBOM "$out/packages.txt"
$opts = @('/nologo','/codepage:65001','/optimize+','/platform:x64','/warnaserror+','/r:System.Net.Http.dll',
    '/r:System.Windows.Forms.dll','/r:System.Drawing.dll',"/resource:$out\packages.txt,packages",
    "/win32icon:$repo\apps\claude-mom\src-tauri\icons\icon.ico","$PSScriptRoot\Downloads.cs","$PSScriptRoot\Window.cs")
$name = 'YClaude-Downloads_0.1.32_x64'
$exe = Join-Path $out "$name.exe"
& $compiler '/target:winexe' "/out:$exe" @opts
if ($LASTEXITCODE) { throw 'Windows build failed' }
if ($VerifySite) {
    $check = Join-Path $out 'OfflineTests.exe'
    & $compiler '/target:exe' '/main:YClaudeDownloads.Check' "/out:$check" @opts "$PSScriptRoot\OfflineTests.cs"
    if ($LASTEXITCODE) { throw 'Offline test build failed' }
    & $check (Resolve-Path $VerifySite).Path $out
    if ($LASTEXITCODE) { throw 'Offline verification failed' }
}
Copy-Item -LiteralPath "$PSScriptRoot/README.txt" -Destination "$out/README.txt"
Compress-Archive -LiteralPath $exe,"$out/README.txt" -DestinationPath "$out/$name.zip" -Force
Get-FileHash -LiteralPath $exe,"$out/$name.zip" -Algorithm SHA256 | Format-List
