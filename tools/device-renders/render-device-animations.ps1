param(
    # Folder holding the downloaded source models (see README.md for names and links).
    [Parameter(Mandatory = $true)][string]$ModelDir,
    # Only render these keys (default: every rendered key).
    [string[]]$Only,
    # AirPods Max finish: silver (default), original, or an "r,g,b" tint in 0-1.
    [string]$MaxColour = 'silver',
    [string]$Blender = 'C:\Program Files\Blender Foundation\Blender 4.2\blender.exe'
)

$ErrorActionPreference = 'Stop'
$repoRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..'))
$work = Join-Path $repoRoot '.build/device-renders'
$outputDir = Join-Path $repoRoot 'ui/assets/device-animations'
Get-Command ffmpeg, ffprobe -ErrorAction Stop | Out-Null
if (!(Test-Path -LiteralPath $Blender)) { throw "Blender not found: $Blender" }
$ModelDir = [IO.Path]::GetFullPath($ModelDir)

# key -> renderer. airpods-4-anc reuses the airpods-4 render; airpods-pro-2 reuses airpods-pro-3.
$keys = @('airpods-4', 'airpods-pro', 'airpods-pro-3', 'airpods-max')
if ($Only) { $keys = $keys | Where-Object { $Only -contains $_ } }

function Invoke-Checked([string]$Exe, [string[]]$Arguments) {
    & $Exe @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Exe failed ($LASTEXITCODE)" }
}

foreach ($key in $keys) {
    $frames = Join-Path $work $key
    if (Test-Path -LiteralPath $frames) { Remove-Item -Recurse -Force -LiteralPath $frames }
    New-Item -ItemType Directory -Force -Path $frames | Out-Null
    if ($key -eq 'airpods-max') {
        Invoke-Checked $Blender @('-b', '--factory-startup', '-P', (Join-Path $PSScriptRoot 'render_max.py'), '--', (Join-Path $ModelDir 'airpods_max.glb'), $frames, $MaxColour)
    } else {
        Invoke-Checked $Blender @('-b', '--factory-startup', '-P', (Join-Path $PSScriptRoot 'render_model.py'), '--', $key, $ModelDir, $frames)
    }
    $targets = switch ($key) {
        'airpods-4' { @('airpods-4', 'airpods-4-anc') }
        'airpods-pro-3' { @('airpods-pro-3', 'airpods-pro-2') }
        default { @($key) }
    }
    foreach ($target in $targets) {
        Invoke-Checked ffmpeg @('-hide_banner', '-loglevel', 'error', '-y', '-framerate', '30', '-start_number', '1', '-i', (Join-Path $frames 'frame_%04d.png'),
            '-c:v', 'libvpx-vp9', '-pix_fmt', 'yuva420p', '-b:v', '0', '-crf', '18', '-auto-alt-ref', '0', '-row-mt', '1', '-an', (Join-Path $outputDir "$target.webm"))
        Copy-Item -Force -LiteralPath (Join-Path $frames 'frame_0001.png') -Destination (Join-Path $outputDir "$target.png")
        Write-Host "Rendered $target"
    }
}
