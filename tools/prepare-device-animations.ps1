param([switch]$ForceDownload)

$ErrorActionPreference = 'Stop'
$repoRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$sourceDir = Join-Path $repoRoot '.build/airpodsdesktop/source'
$checkDir = Join-Path $repoRoot '.build/airpodsdesktop/checks'
$outputDir = Join-Path $repoRoot 'ui/assets/device-animations'
foreach ($directory in @($sourceDir, $checkDir, $outputDir)) {
    $resolved = [IO.Path]::GetFullPath($directory)
    if (!$resolved.StartsWith($repoRoot + [IO.Path]::DirectorySeparatorChar, [StringComparison]::OrdinalIgnoreCase)) { throw "Output escapes repository: $resolved" }
    New-Item -ItemType Directory -Force -Path $resolved | Out-Null
}
Get-Command ffmpeg, ffprobe -ErrorAction Stop | Out-Null
$revision = 'bc5c1224963ebb2a00b9eb4bcb6a17851ee3ec9a'
$upstream = 'https://github.com/SpriteOvO/AirPodsDesktop'
$rawBase = "https://raw.githubusercontent.com/SpriteOvO/AirPodsDesktop/$revision"
$filter = 'fps=30,format=rgba,colorkey=0xFF00FF:0.18:0.08,negate=components=r+g+b,despill=type=green:mix=1,negate=components=r+g+b,split=2[color][mask];[mask]alphaextract,erosion,gblur=sigma=0.65[soft];[color][soft]alphamerge,format=yuva420p'
# Only the models that have no own render yet. The others come from tools/device-renders.
$models = [ordered]@{
    'airpods-1' = 'AirPods_1'; 'airpods-2' = 'AirPods_2'; 'airpods-3' = 'AirPods_3'
}
function Invoke-FFmpeg([string[]]$Arguments) {
    & ffmpeg -hide_banner -loglevel error -y @Arguments
    if ($LASTEXITCODE -ne 0) { throw "ffmpeg failed ($LASTEXITCODE): $Arguments" }
}
function Get-VideoInfo([string]$Path) {
    $json = & ffprobe -v error -select_streams v:0 -show_entries 'stream=width,height,r_frame_rate:stream_tags=alpha_mode:format=duration' -of json $Path
    if ($LASTEXITCODE -ne 0) { throw "ffprobe failed: $Path" }
    return ($json | ConvertFrom-Json)
}
function Get-CornerOffsets([int]$Width, [int]$Height, [int]$Channels) {
    return @(0, (($Width - 1) * $Channels), (($Height - 1) * $Width * $Channels), (($Width * $Height - 1) * $Channels))
}
$assets = @()
foreach ($key in $models.Keys) {
    $name = $models[$key]
    $sourceUrl = "$rawBase/Source/Resource/Video/$name.avi"
    $sourcePath = Join-Path $sourceDir ($name.Replace('/', '_') + '.avi')
    if ($ForceDownload -or !(Test-Path -LiteralPath $sourcePath)) { Invoke-WebRequest -Uri $sourceUrl -OutFile $sourcePath }
    $sourceInfo = Get-VideoInfo $sourcePath
    # Preserve thin headbands in the smaller native Max render. Never upscale the source.
    $assetFilter = if ($sourceInfo.streams[0].width -lt 600) { $filter.Replace('erosion,gblur=sigma=0.65', 'gblur=sigma=0.35') } else { $filter }
    $sourceFrame = Join-Path $checkDir "$key-source.rgb"
    Invoke-FFmpeg @('-i', $sourcePath, '-frames:v', '1', '-pix_fmt', 'rgb24', '-f', 'rawvideo', $sourceFrame)
    $rgb = [IO.File]::ReadAllBytes($sourceFrame)
    $sourceCorners = @()
    foreach ($offset in (Get-CornerOffsets $sourceInfo.streams[0].width $sourceInfo.streams[0].height 3)) {
        $corner = @([int]$rgb[$offset], [int]$rgb[$offset + 1], [int]$rgb[$offset + 2])
        $sourceCorners += ,$corner
        if ($corner[0] -lt 200 -or $corner[1] -gt 60 -or $corner[2] -lt 200) { throw "Unexpected matte for $key`: $corner" }
    }
    $videoPath = Join-Path $outputDir "$key.webm"
    $posterPath = Join-Path $outputDir "$key.png"
    Invoke-FFmpeg @('-i', $sourcePath, '-vf', $assetFilter, '-c:v', 'libvpx-vp9', '-b:v', '0', '-crf', '10', '-auto-alt-ref', '0', '-row-mt', '1', '-an', $videoPath)
    Invoke-FFmpeg @('-i', $sourcePath, '-vf', ($assetFilter + ',format=rgba'), '-frames:v', '1', '-update', '1', $posterPath)
    $outputInfo = Get-VideoInfo $videoPath
    if ($outputInfo.streams[0].width -ne $sourceInfo.streams[0].width -or $outputInfo.streams[0].height -ne $sourceInfo.streams[0].height -or $outputInfo.streams[0].tags.alpha_mode -ne '1') { throw "Invalid output metadata for $key" }
    $alphaChecks = @()
    foreach ($kind in @('video', 'poster')) {
        $decoded = Join-Path $checkDir "$key-$kind.rgba"
        if ($kind -eq 'video') {
            Invoke-FFmpeg @('-c:v', 'libvpx-vp9', '-i', $videoPath, '-frames:v', '1', '-pix_fmt', 'rgba', '-f', 'rawvideo', $decoded)
        } else {
            Invoke-FFmpeg @('-i', $posterPath, '-frames:v', '1', '-pix_fmt', 'rgba', '-f', 'rawvideo', $decoded)
        }
        $rgba = [IO.File]::ReadAllBytes($decoded)
        $alphas = @()
        foreach ($offset in (Get-CornerOffsets $outputInfo.streams[0].width $outputInfo.streams[0].height 4)) {
            $alpha = [int]$rgba[$offset + 3]
            $alphas += $alpha
            if ($alpha -ne 0) { throw "Nontransparent $kind corner for $key`: $alpha" }
        }
        $alphaChecks += [ordered]@{ kind = $kind; cornerAlpha = $alphas }
    }
    $assets += [ordered]@{
        key = $key; upstreamPath = "Source/Resource/Video/$name.avi"; sourceUrl = $sourceUrl
        filter = $assetFilter
        sourceSha256 = (Get-FileHash -Algorithm SHA256 -LiteralPath $sourcePath).Hash.ToLowerInvariant()
        sourceWidth = $sourceInfo.streams[0].width; sourceHeight = $sourceInfo.streams[0].height
        sourceCornerRgb = $sourceCorners
        video = "$key.webm"; videoSha256 = (Get-FileHash -Algorithm SHA256 -LiteralPath $videoPath).Hash.ToLowerInvariant()
        poster = "$key.png"; posterSha256 = (Get-FileHash -Algorithm SHA256 -LiteralPath $posterPath).Hash.ToLowerInvariant()
        width = $outputInfo.streams[0].width; height = $outputInfo.streams[0].height
        durationSeconds = [double]::Parse($outputInfo.format.duration, [Globalization.CultureInfo]::InvariantCulture)
        alphaChecks = $alphaChecks
    }
    Write-Host "Prepared and verified $key"
}
$licensePath = Join-Path $outputDir 'LICENSE.upstream.txt'
if ($ForceDownload -or !(Test-Path -LiteralPath $licensePath)) { Invoke-WebRequest -Uri "$rawBase/LICENSE" -OutFile $licensePath }
$ffmpegVersion = (& ffmpeg -version | Select-Object -First 1)
if ($LASTEXITCODE -ne 0) { throw 'Unable to inspect ffmpeg version' }
$manifest = [ordered]@{
    upstreamRepository = $upstream; revision = $revision
    provenanceEvidence = "$upstream/commit/$revision"
    provenance = "The pinned upstream commit states that every model animation was converted from Apple's SharingDeviceAssets renders."
    rightsStatus = 'Unresolved for Apple-derived assets. Upstream GPL-3.0 license does not establish Apple redistribution permission. Local prototype only; obtain appropriate rights before distribution.'
    upstreamLicense = 'LICENSE.upstream.txt'; upstreamLicenseSha256 = (Get-FileHash -Algorithm SHA256 -LiteralPath $licensePath).Hash.ToLowerInvariant()
    conversion = [ordered]@{ filter = $filter; codec = 'libvpx-vp9'; arguments = '-b:v 0 -crf 10 -auto-alt-ref 0 -row-mt 1 -an'; poster = 'first frame with same filter, format=rgba'; ffmpeg = $ffmpegVersion; framing = 'Native source width, height and framing preserved without upscaling. Alpha-only antialiasing; gentler mask for the smaller Max source.' }
    assets = $assets
}
$manifest | ConvertTo-Json -Depth 12 | Set-Content -Encoding UTF8 (Join-Path $outputDir 'provenance.json')
Write-Host "Prepared $($assets.Count) models. Source AVIs and verification buffers remain under ignored .build/airpodsdesktop."
