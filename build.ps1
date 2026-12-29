param([switch]$SkipBuild, [switch]$Installer, [string]$IsccPath = $env:ISCC_PATH)
$ErrorActionPreference = 'Stop'
Push-Location $PSScriptRoot
try {
    if ($Installer) {
        if (-not $IsccPath) {
            $IsccPath = @(
                (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source
                (Join-Path $PSScriptRoot '..\.tools\inno-xiv\tools\ISCC.exe')
                (Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe')
                (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe')
            ) | Where-Object { $_ -and (Test-Path -LiteralPath $_ -PathType Leaf) } | Select-Object -First 1
        }
        if (-not $IsccPath) { throw 'Inno Setup compiler not found. Specify -IsccPath or set ISCC_PATH.' }
    }
    if (-not $SkipBuild) {
        & cargo build --locked --release
        if ($LASTEXITCODE -ne 0) { throw 'Rust build failed' }
    }
    foreach ($tool in 'ffmpeg.exe','ffprobe.exe') {
        if (-not (Test-Path -LiteralPath (Join-Path $PSScriptRoot "tools\$tool"))) {
            throw "Missing tools\$tool. See README.md."
        }
    }
    $version = (Get-Item -LiteralPath 'target\release\xivreplay.exe').VersionInfo.ProductVersion
    $package = 'xivReplay'
    $defines = @()
    if ($version -match '^(\d+\.\d+\.\d+)-') {
        # Keep running portable previews intact when building the next one.
        $package = "xivReplay-$version"
        $defines = @('/DPreview', "/DNumericVersion=$($Matches[1])", "/DPreviewPackage=$package")
    }
    $destination = Join-Path $PSScriptRoot "dist\$package"
    New-Item -ItemType Directory -Force "$destination\tools" | Out-Null
    Copy-Item -LiteralPath 'target\release\xivreplay.exe' -Destination "$destination\xivReplay.exe"
    Copy-Item -LiteralPath 'tools\ffmpeg.exe','tools\ffprobe.exe','tools\FFMPEG-README.txt','tools\FFMPEG-LICENSE.txt' -Destination "$destination\tools"
    $workerFiles = @('xiv-gpu-v2.exe', 'xiv-gpu-v2-source.tar.xz', 'xiv-gpu-v2-notice.txt')
    if (Test-Path -LiteralPath "tools\$($workerFiles[0])" -PathType Leaf) {
        foreach ($file in $workerFiles) {
            if (-not (Test-Path -LiteralPath "tools\$file" -PathType Leaf)) {
                throw "Missing tools\$file. Rebuild the GPU worker using tools\gpu\README.md."
            }
            Copy-Item -LiteralPath "tools\$file" -Destination "$destination\tools"
        }
        Copy-Item -LiteralPath 'tools\Test-NVENC.cmd' -Destination "$destination\tools"
        $defines += '/DGpuWorker'
    } elseif (Test-Path -LiteralPath "$destination\tools\$($workerFiles[0])") {
        throw "Stale GPU worker in $destination. Use a clean package directory."
    }
    Copy-Item -LiteralPath 'distribution\README.md','distribution\VALIDATION.md','vendor\THIRD-PARTY-LICENSES.txt' -Destination $destination
    Copy-Item -LiteralPath 'LICENSE.txt' -Destination "$destination\LICENSE"
    Copy-Item -LiteralPath 'vendor\eframe\REPLAY-LITE-PATCH.md' -Destination "$destination\RUNTIME-PATCH.txt"
    Get-ChildItem -LiteralPath $destination -Recurse -File | Where-Object Name -ne 'SHA256SUMS.txt' | Get-FileHash -Algorithm SHA256 | ForEach-Object {
        '{0}  {1}' -f $_.Hash, $_.Path.Substring($destination.Length+1)
    } | Set-Content -LiteralPath "$destination\SHA256SUMS.txt" -Encoding utf8
    Compress-Archive -LiteralPath $destination -DestinationPath (Join-Path $PSScriptRoot "dist\$package.zip") -Force
    Write-Output $destination
    if ($Installer) {
        & $IsccPath /Q @defines 'distribution\installer.iss'
        if ($LASTEXITCODE -ne 0) { throw 'Installer build failed' }
        Write-Output (Get-Item -LiteralPath "dist\$package-Setup.exe").FullName
    }
} finally { Pop-Location }
