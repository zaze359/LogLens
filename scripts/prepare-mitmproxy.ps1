# 下载 mitmproxy 官方预编译包，解压为 LogLens 的内置抓包资源（Windows）。
#
# 用法: powershell -ExecutionPolicy Bypass -File .\scripts\prepare-mitmproxy.ps1 [-Force] [-Version <v>]
#   -Force          已有资源也重新下载并覆盖
#   -Version <v>    指定版本，默认 12.3.1
#
# 产物: src-tauri\resources\mitmproxy\VERSION + <解压后的原始目录>

param(
    [switch]$Force,
    [string]$Version = '12.3.1'
)

$ErrorActionPreference = 'Stop'
try { [Console]::OutputEncoding = [System.Text.Encoding]::UTF8 } catch { }

$Root = Split-Path -Parent $PSScriptRoot
$Dest = Join-Path $Root 'src-tauri\resources\mitmproxy'
$Base = 'https://downloads.mitmproxy.org'
$Utf8NoBom = [System.Text.UTF8Encoding]::new($false)

$pkg = "mitmproxy-$Version-windows-x86_64.zip"
$url = "$Base/$Version/$pkg"
Write-Host "mitmproxy 内置资源准备 · Windows x64 · v$Version"
Write-Host "  下载: $url"

$versionFile = Join-Path $Dest 'VERSION'
if (-not $Force -and (Test-Path $versionFile) -and ((Get-Content $versionFile -Raw).Trim() -eq $Version)) {
    Write-Host "已存在 v$Version 资源，跳过（-Force 可强制重下）" -ForegroundColor Green
    exit 0
}

$tmp = Join-Path ([IO.Path]::GetTempPath()) ("loglens-mitm-dl-" + [guid]::NewGuid().ToString('N'))
$extract = Join-Path $tmp 'extract'
New-Item -ItemType Directory -Force -Path $extract | Out-Null
try {
    $archive = Join-Path $tmp $pkg
    Invoke-WebRequest -Uri $url -OutFile $archive -UseBasicParsing -TimeoutSec 600
    if (-not (Test-Path $archive) -or (Get-Item $archive).Length -eq 0) {
        throw "下载结果为空: $url"
    }

    Expand-Archive -Path $archive -DestinationPath $extract -Force

    $exe = Get-ChildItem -Path $extract -Recurse -Filter 'mitmdump.exe' -File | Select-Object -First 1
    if (-not $exe) {
        throw "解压结果里找不到 mitmdump.exe"
    }

    if (Test-Path $Dest) { Remove-Item -Recurse -Force $Dest }
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $Dest) | Out-Null
    Move-Item -Path $extract -Destination $Dest
    [IO.File]::WriteAllText($versionFile, "$Version`n", $Utf8NoBom)

    Write-Host "完成: $Dest" -ForegroundColor Green
    Write-Host "  内置版本: $Version"
    Write-Host "  顶层内容: $((Get-ChildItem $Dest | Select-Object -ExpandProperty Name) -join ' ')"
}
finally {
    if (Test-Path $tmp) { Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue }
}
