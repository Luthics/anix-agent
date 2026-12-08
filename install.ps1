# One-line Windows installer for anix-agent (https://github.com/Luthics/anix-tui)
# Requires Windows 10 (1809+) or Windows 11 (built-in tar.exe and curl.exe).
#
# Usage (PowerShell 5.1 / PowerShell 7):
#   irm https://raw.githubusercontent.com/Luthics/anix-tui/main/install.ps1 | iex
#
# Environment overrides (for `irm ... | iex`):
#   $env:ANIX_AGENT_VERSION  = "v0.0.6"          # Pin anix-agent release tag (alias: ANIX_TUI_VERSION; default: latest)
#   $env:ANIX_VERSION        = "v0.0.14"         # Pin underlying anix runtime tag
#   $env:ANIX_PREFIX         = "$HOME\.local"    # Install prefix (default: %USERPROFILE%\.local)
#   $env:ANIX_AGENT_ONLY     = "1"               # Install anix-agent only (alias: ANIX_TUI_ONLY)
#   $env:ANIX_WITH_ANIX      = "1"               # Force install/upgrade anix even if already present
#   $env:ANIX_NO_MODIFY_PATH = "1"               # Skip adding bin dir to User PATH
#   $env:ANIX_AGENT_REPO     = "Luthics/anix-tui" # Override release repo (alias: ANIX_TUI_REPO)
#   $env:GITHUB_TOKEN / $env:GH_TOKEN            # Optional token for private repos
param(
    [string]$Version = "",
    [string]$AnixVersion = "",
    [string]$Prefix = "",
    [switch]$AgentOnly,
    [switch]$TuiOnly,
    [switch]$WithAnix,
    [switch]$NoModifyPath
)

$ErrorActionPreference = "Stop"
if ($PSVersionTable.PSVersion.Major -lt 6) {
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
}

$Repo = if ($env:ANIX_AGENT_REPO) { $env:ANIX_AGENT_REPO } elseif ($env:ANIX_TUI_REPO) { $env:ANIX_TUI_REPO } else { "Luthics/anix-tui" }
$AnixRepo = if ($env:ANIX_REPO) { $env:ANIX_REPO } else { "Luthics/anix" }
$HomeDir = if ($env:USERPROFILE) { $env:USERPROFILE } elseif ($env:HOME) { $env:HOME } else { $HOME }
if (-not $Prefix) {
    $Prefix = if ($env:ANIX_PREFIX) { $env:ANIX_PREFIX } else { Join-Path $HomeDir ".local" }
}
if (-not $Version -and $env:ANIX_AGENT_VERSION) { $Version = $env:ANIX_AGENT_VERSION }
if (-not $Version -and $env:ANIX_TUI_VERSION) { $Version = $env:ANIX_TUI_VERSION }
if (-not $AnixVersion -and $env:ANIX_VERSION) { $AnixVersion = $env:ANIX_VERSION }
if ($AnixVersion) { $WithAnix = $true }
if ($TuiOnly) { $AgentOnly = $true }
if (-not $AgentOnly -and ($env:ANIX_AGENT_ONLY -eq "1" -or $env:ANIX_TUI_ONLY -eq "1")) { $AgentOnly = $true }
if (-not $WithAnix -and $env:ANIX_WITH_ANIX -eq "1") { $WithAnix = $true }
if (-not $NoModifyPath -and $env:ANIX_NO_MODIFY_PATH -eq "1") { $NoModifyPath = $true }
$Token = if ($env:GITHUB_TOKEN) { $env:GITHUB_TOKEN } elseif ($env:GH_TOKEN) { $env:GH_TOKEN } else { "" }

function Get-AgentTarget {
    $arch = $null
    try {
        $arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
    } catch {
        $arch = $env:PROCESSOR_ARCHITECTURE
    }
    switch -Regex ($arch) {
        "^(X64|AMD64)$" { return "x86_64-pc-windows-msvc" }
        "^Arm64$"       { return "aarch64-pc-windows-msvc" }
        default         { throw "Unsupported Windows architecture: $arch" }
    }
}

function Resolve-LatestVersion {
    if (Get-Command curl.exe -ErrorAction SilentlyContinue) {
        $eff = & curl.exe -fsSL -o NUL -w "%{url_effective}" "https://github.com/$Repo/releases/latest" 2>$null
        if ($LASTEXITCODE -eq 0 -and $eff) {
            $tag = ($eff.TrimEnd('/') -split '/')[-1]
            if ($tag -like "v*") { return $tag }
        }
    }
    try {
        $headers = @{ Accept = "application/vnd.github+json"; "User-Agent" = "anix-agent-installer" }
        if ($Token) { $headers["Authorization"] = "Bearer $Token" }
        $rel = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers $headers
        if ($rel.tag_name -like "v*") { return $rel.tag_name }
    } catch {}
    if (Get-Command gh -ErrorAction SilentlyContinue) {
        $tag = (& gh release view -R $Repo --json tagName -q .tagName 2>$null)
        if ($LASTEXITCODE -eq 0 -and $tag -and $tag.Trim() -like "v*") { return $tag.Trim() }
    }
    throw "Failed to resolve latest release tag for $Repo. Set `$env:ANIX_AGENT_VERSION or log in with 'gh auth login'."
}

function Try-DownloadReleaseAssets([string]$DestDir, [string]$ArchiveName) {
    $baseUrl = "https://github.com/$Repo/releases/download/$Version"
    $archiveDest = Join-Path $DestDir $ArchiveName
    $sumsDest = Join-Path $DestDir "SHA256SUMS.txt"

    Remove-Item -Force -ErrorAction SilentlyContinue $archiveDest, $sumsDest

    try {
        Invoke-WebRequest -Uri "$baseUrl/$ArchiveName" -OutFile $archiveDest -UseBasicParsing
        Invoke-WebRequest -Uri "$baseUrl/SHA256SUMS.txt" -OutFile $sumsDest -UseBasicParsing
        return $true
    } catch {
        Remove-Item -Force -ErrorAction SilentlyContinue $archiveDest, $sumsDest
    }

    if (Get-Command gh -ErrorAction SilentlyContinue) {
        & gh release download $Version -R $Repo -p $ArchiveName -p "SHA256SUMS.txt" -D $DestDir --clobber 2>$null
        if ($LASTEXITCODE -eq 0 -and (Test-Path $archiveDest) -and (Test-Path $sumsDest)) { return $true }
    }

    if ($Token) {
        try {
            $headers = @{ Authorization = "Bearer $Token"; Accept = "application/vnd.github+json"; "User-Agent" = "anix-agent-installer" }
            $rel = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/tags/$Version" -Headers $headers
            foreach ($name in @($ArchiveName, "SHA256SUMS.txt")) {
                $asset = $rel.assets | Where-Object { $_.name -eq $name } | Select-Object -First 1
                if (-not $asset) { return $false }
                $dlHeaders = @{ Authorization = "Bearer $Token"; Accept = "application/octet-stream"; "User-Agent" = "anix-agent-installer" }
                Invoke-WebRequest -Uri $asset.url -Headers $dlHeaders -OutFile (Join-Path $DestDir $name) -UseBasicParsing
            }
            return $true
        } catch {
            Remove-Item -Force -ErrorAction SilentlyContinue $archiveDest, $sumsDest
        }
    }

    return $false
}

function Verify-Sha256([string]$ArchivePath, [string]$SumsPath) {
    $fileName = Split-Path -Leaf $ArchivePath
    $expected = $null
    foreach ($line in (Get-Content -Path $SumsPath)) {
        $parts = ($line.Trim() -split "\s+", 2)
        if ($parts.Length -eq 2 -and $parts[1].TrimStart('*') -eq $fileName) {
            $expected = $parts[0].ToLowerInvariant()
            break
        }
    }
    if (-not $expected) { throw "Checksum entry for '$fileName' not found in SHA256SUMS.txt" }
    $actual = (Get-FileHash -Path $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $expected) {
        throw "SHA-256 mismatch for $fileName (expected $expected, got $actual)"
    }
}

function Install-Binary([string]$Src, [string]$Dst) {
    $parent = Split-Path -Parent $Dst
    if (-not (Test-Path $parent)) { New-Item -ItemType Directory -Force -Path $parent | Out-Null }
    $tmp = Join-Path $parent (".$(Split-Path -Leaf $Dst).upd.$([guid]::NewGuid().ToString('N'))")
    Copy-Item -Path $Src -Destination $tmp -Force
    if (Test-Path $Dst) {
        $old = Join-Path $parent (".$(Split-Path -Leaf $Dst).old.$PID")
        Remove-Item -Force -ErrorAction SilentlyContinue $old
        try { Move-Item -Path $Dst -Destination $old -Force } catch {}
    }
    Move-Item -Path $tmp -Destination $Dst -Force
}

function Ensure-UserPath([string]$BinDir) {
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $entries = @()
    if ($userPath) { $entries = $userPath -split ';' | Where-Object { $_ -ne "" } }
    $normTarget = $BinDir.TrimEnd('\')
    $already = $entries | Where-Object { $_.TrimEnd('\') -ieq $normTarget }
    if (-not $already) {
        $newPath = if ($userPath) { "$BinDir;$userPath" } else { $BinDir }
        [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
        Write-Host "==> Added $BinDir to User PATH (restart terminal for new shells)"
    }
    $sessEntries = ($env:Path -split ';') | Where-Object { $_.TrimEnd('\') -ieq $normTarget }
    if (-not $sessEntries) {
        $env:Path = "$BinDir;$env:Path"
    }
}

if (-not (Get-Command tar.exe -ErrorAction SilentlyContinue)) {
    throw "tar.exe not found. Windows 10 (1809+) or Windows 11 is required."
}

$Target = Get-AgentTarget
if (-not $Version) { $Version = Resolve-LatestVersion }
if ($Version -notlike "v*") { $Version = "v$Version" }

$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("anix-agent-install-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null

try {
    Write-Host "==> Installing anix-agent $Version ($Target)"
    $Stem = "anix-agent-$Version-$Target"
    $Archive = "$Stem.tar.gz"
    if (-not (Try-DownloadReleaseAssets -DestDir $TmpDir -ArchiveName $Archive)) {
        $LegacyStem = "anix-tui-$Version-$Target"
        $LegacyArchive = "$LegacyStem.tar.gz"
        if (Try-DownloadReleaseAssets -DestDir $TmpDir -ArchiveName $LegacyArchive) {
            $Stem = $LegacyStem
            $Archive = $LegacyArchive
        } else {
            throw "Failed to download $Archive from $Repo ($Version). Ensure the release has a Windows build or set `$env:GITHUB_TOKEN."
        }
    }

    Write-Host "==> Verifying SHA-256 checksum ..."
    Verify-Sha256 -ArchivePath (Join-Path $TmpDir $Archive) -SumsPath (Join-Path $TmpDir "SHA256SUMS.txt")

    Write-Host "==> Extracting and installing into $Prefix\bin ..."
    & tar.exe -xzf (Join-Path $TmpDir $Archive) -C $TmpDir
    if ($LASTEXITCODE -ne 0) { throw "tar.exe extraction failed with exit code $LASTEXITCODE" }

    $Stage = Join-Path $TmpDir $Stem
    $AgentSrc = Join-Path $Stage "bin\anix-agent.exe"
    $LegacySrc = Join-Path $Stage "bin\anix-tui.exe"
    if (Test-Path $AgentSrc) {
        $BinName = "anix-agent"
        $BinSrc = $AgentSrc
    } elseif (Test-Path $LegacySrc) {
        $BinName = "anix-tui"
        $BinSrc = $LegacySrc
    } else {
        throw "Unexpected archive layout: missing $AgentSrc"
    }

    $BinDir = Join-Path $Prefix "bin"
    $BinDst = Join-Path $BinDir "$BinName.exe"
    Install-Binary $BinSrc $BinDst

    if (-not $NoModifyPath) {
        Ensure-UserPath $BinDir
    }

    # Bootstrap underlying `anix` runtime via `anix-agent.exe update --anix-only` (unified Rust installer).
    if (-not $AgentOnly) {
        $hasAnix = (Test-Path (Join-Path $BinDir "anix.exe")) -or ($null -ne (Get-Command anix.exe -ErrorAction SilentlyContinue))
        if (-not $hasAnix -or $WithAnix) {
            Write-Host ""
            Write-Host "==> Bootstrapping Anix runtime ($AnixRepo) via $BinName update ..."
            $updateArgs = @("update", "--anix-only", "--prefix", $Prefix)
            if ($AnixVersion) {
                $updateArgs += @("--anix-version", $AnixVersion)
            } elseif ($WithAnix) {
                $updateArgs += "--force"
            }
            $prevAnixRepo = $env:ANIX_REPO
            $env:ANIX_REPO = $AnixRepo
            try {
                & $BinDst @updateArgs
                if ($LASTEXITCODE -ne 0) {
                    throw "$BinName update --anix-only failed (exit code $LASTEXITCODE). Use -AgentOnly to skip."
                }
            } finally {
                $env:ANIX_REPO = $prevAnixRepo
            }
        }
    }

    Write-Host ""
    Write-Host "Installed $BinName successfully:"
    Write-Host "  $(& $BinDst --version)"
    $anixExe = Join-Path $BinDir "anix.exe"
    if (Test-Path $anixExe) {
        Write-Host "  $(& $anixExe --version)"
    }
    Write-Host "  Binary: $BinDst"
    Write-Host ""
    Write-Host "Next steps:"
    Write-Host "  1. Verify runtime: anix --doctor"
    Write-Host "  2. Launch TUI:     $BinName"
    if ($BinName -eq "anix-agent") {
        Write-Host "  3. Launch WebUI:   anix-agent web"
        Write-Host "  4. Future updates: anix-agent update"
    } else {
        Write-Host "  3. Future updates: $BinName update"
    }
} finally {
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $TmpDir
}
