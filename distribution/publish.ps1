# Publish only the already-built installer, never the source tree or user data.
param([switch]$Publish)
$ErrorActionPreference = 'Stop'
Push-Location (Split-Path -Parent $PSScriptRoot)
try {
    $cli = (Get-Command gh.exe -ErrorAction SilentlyContinue).Source
    if (-not $cli) { $cli = (Resolve-Path '..\.tools\xiv-gh\bin\gh.exe').Path }
    $repo = (Get-Content -Raw 'distribution/release-repo.txt').Trim()
    if ($repo -ne 'uraniloks/xivReplay') { throw 'Unexpected release target' }
    $version = ((Get-Content -Raw Cargo.toml) -split 'version = "')[1].Split('"')[0]
    if ($version -notmatch '^\d+\.\d+\.\d+$') { throw 'Expected a stable version' }
    $tag = "v$version"
    $notes = "distribution/$tag.md"
    if (-not (Test-Path -LiteralPath $notes -PathType Leaf)) { throw "Missing $notes" }
    $setup = Get-Item -LiteralPath 'dist/xivReplay-Setup.exe'
    foreach ($item in @($setup, (Get-Item 'dist/xivReplay/xivReplay.exe'), (Get-Item 'target/release/xivreplay.exe'))) {
        if ($item.VersionInfo.ProductVersion.Trim() -ne $version) { throw "Wrong version in $($item.Name)" }
    }
    $hash = 'sha256:' + (Get-FileHash -LiteralPath $setup.FullName).Hash.ToLowerInvariant()
    $list = & $cli api "repos/$repo/releases?per_page=100" | ConvertFrom-Json
    if ($LASTEXITCODE) { throw 'Cannot list releases' }
    if ($list | Where-Object { !$_.draft -and !$_.prerelease -and $_.tag_name -match '^v\d+\.\d+\.\d+$' -and [version]($_.tag_name.Substring(1)) -ge [version]$version }) {
        throw 'Release is already live or a newer version exists'
    }
    if (-not ($list | Where-Object tag_name -eq $tag)) {
        & $cli release create $tag $setup.FullName --repo $repo --draft --title "xivReplay $version" --notes-file $notes
        if ($LASTEXITCODE) { throw 'Draft creation failed' }
    }
    $draft = & $cli api "repos/$repo/releases?per_page=100" | ConvertFrom-Json | ForEach-Object { $_ } | Where-Object tag_name -eq $tag
    if (!$draft.draft -or $draft.prerelease -or $draft.assets.Count -ne 1) { throw 'Unexpected release draft' }
    $asset = $draft.assets[0]
    if ($asset.name -cne $setup.Name -or $asset.state -ne 'uploaded' -or $asset.size -ne $setup.Length -or $asset.digest -ne $hash) { throw 'GitHub asset verification failed' }
    Write-Output "Verified $tag $hash"
    if ($Publish) {
        & $cli release edit $tag --repo $repo --draft=false --latest
        if ($LASTEXITCODE) { throw 'Failed to publish draft' }
    }
} finally { Pop-Location }
