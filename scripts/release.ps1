[CmdletBinding()]
param(
    [Parameter(Mandatory = $false)]
    [string]$Tag = "dry-run",

    [Parameter(Mandatory = $false)]
    [string]$PortalTarget = "pi5",

    [Parameter(Mandatory = $false)]
    [string]$PortalUrl = "",

    [Parameter(Mandatory = $false)]
    [string]$SigningKeyPath = "",

    [switch]$DryRun
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

if (-not $DryRun -and ([string]::IsNullOrWhiteSpace($Tag) -or $Tag -eq "dry-run")) {
    Write-Error "A release -Tag is required when not using -DryRun."
    exit 1
}

if ([string]::IsNullOrWhiteSpace($PortalUrl)) {
    if (-not [string]::IsNullOrWhiteSpace($env:DUKE_PORTAL_URL)) {
        $PortalUrl = $env:DUKE_PORTAL_URL.TrimEnd("/")
    } else {
        $PortalUrl = "https://portal.dukelink.org"
    }
} else {
    $PortalUrl = $PortalUrl.TrimEnd("/")
}

if ([string]::IsNullOrWhiteSpace($SigningKeyPath)) {
    if (-not [string]::IsNullOrWhiteSpace($env:TAURI_SIGNING_PRIVATE_KEY_PATH)) {
        $SigningKeyPath = $env:TAURI_SIGNING_PRIVATE_KEY_PATH
    } else {
        $SigningKeyPath = Join-Path $env:USERPROFILE ".duke-link\updater.key"
    }
}

function Invoke-SafeSsh {
    param(
        [Parameter(Mandatory = $true)][string]$Target,
        [Parameter(Mandatory = $true)][string]$Script,
        [int]$TimeoutMs = 30000
    )
    $lfScript = $Script.Replace("`r`n", "`n").Replace("`r", "`n"); $b64 = [Convert]::ToBase64String([System.Text.UTF8Encoding]::new($false).GetBytes($lfScript))
    $out = [System.IO.Path]::GetTempFileName()
    $err = [System.IO.Path]::GetTempFileName()
    try {
        $p = Start-Process -FilePath "ssh.exe" `
            -ArgumentList @("-o", "BatchMode=yes", "-o", "ConnectTimeout=10", $Target, "echo $b64 | base64 -d | bash") `
            -RedirectStandardOutput $out `
            -RedirectStandardError $err `
            -NoNewWindow -PassThru
        $null = $p.Handle
        if (-not $p.WaitForExit($TimeoutMs)) {
            $p.Kill()
            throw "SSH command timed out after ${TimeoutMs}ms ($Target)"
        }
        $stdout = [System.IO.File]::ReadAllText($out)
        $stderr = [System.IO.File]::ReadAllText($err)
        if ($p.ExitCode -ne 0) {
            throw "SSH command failed (exit $($p.ExitCode)): $stderr"
        }
        return $stdout
    }
    finally {
        Remove-Item $out, $err -Force -ErrorAction SilentlyContinue
    }
}

function Invoke-SafeScp {
    param(
        [Parameter(Mandatory = $true)][string]$LocalPath,
        [Parameter(Mandatory = $true)][string]$RemoteSpec,
        [int]$TimeoutMs = 120000
    )
    $out = [System.IO.Path]::GetTempFileName()
    $err = [System.IO.Path]::GetTempFileName()
    try {
        $p = Start-Process -FilePath "scp.exe" `
            -ArgumentList @("-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "`"$LocalPath`"", "`"$RemoteSpec`"") `
            -RedirectStandardOutput $out `
            -RedirectStandardError $err `
            -NoNewWindow -PassThru
        $null = $p.Handle
        if (-not $p.WaitForExit($TimeoutMs)) {
            $p.Kill()
            throw "SCP upload timed out after ${TimeoutMs}ms ($RemoteSpec)"
        }
        $stderr = [System.IO.File]::ReadAllText($err)
        if ($p.ExitCode -ne 0) {
            throw "SCP upload failed (exit $($p.ExitCode)): $stderr"
        }
    }
    finally {
        Remove-Item $out, $err -Force -ErrorAction SilentlyContinue
    }
}

$repoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $repoRoot
try {
    Write-Output "=== [1/5] Validate versions, Tauri updater & deep-link config ==="
    $cargoTomlText = [System.IO.File]::ReadAllText((Join-Path $repoRoot "Cargo.toml"), [System.Text.UTF8Encoding]::new($false))
    $cargoVerMatch = [regex]::Match($cargoTomlText, '(?m)^\s*version\s*=\s*"([^"]+)"')
    if (-not $cargoVerMatch.Success) {
        Write-Error "Could not parse workspace version from Cargo.toml"
        exit 1
    }
    $cargoVersion = $cargoVerMatch.Groups[1].Value

    $pkgJsonPath = Join-Path $repoRoot "crates\client-app\package.json"
    $pkgJson = Get-Content -Path $pkgJsonPath -Raw | ConvertFrom-Json
    $pkgVersion = [string]$pkgJson.version

    $tauriConfPath = Join-Path $repoRoot "crates\client-app\src-tauri\tauri.conf.json"
    $tauriConf = Get-Content -Path $tauriConfPath -Raw | ConvertFrom-Json
    $tauriVersion = [string]$tauriConf.version

    if ($cargoVersion -ne $pkgVersion -or $cargoVersion -ne $tauriVersion) {
        Write-Error "Version mismatch: Cargo.toml=$cargoVersion, package.json=$pkgVersion, tauri.conf.json=$tauriVersion"
        exit 1
    }
    if (-not $tauriConf.bundle.createUpdaterArtifacts) {
        Write-Error "tauri.conf.json must enable bundle.createUpdaterArtifacts = true"
        exit 1
    }
    if ([string]::IsNullOrWhiteSpace([string]$tauriConf.plugins.updater.pubkey)) {
        Write-Error "tauri.conf.json is missing plugins.updater.pubkey"
        exit 1
    }
    $schemes = @($tauriConf.plugins.'deep-link'.desktop.schemes)
    if ($schemes -notcontains "dukelink") {
        Write-Error "tauri.conf.json must register deep-link scheme 'dukelink'"
        exit 1
    }
    Write-Output "Version lockstep verified: v$cargoVersion (Cargo.toml == package.json == tauri.conf.json)"
    Write-Output "Updater endpoint(s): $(($tauriConf.plugins.updater.endpoints) -join ', ')"
    Write-Output "Deep-link schemes:   $($schemes -join ', ')"
    Write-Output "Signing key present: $(Test-Path $SigningKeyPath) ($SigningKeyPath)"

    Write-Output "=== [2/5] Frontend typecheck & Vite build ==="
    Push-Location (Join-Path $repoRoot "crates\client-app")
    try {
        & npx tsc --noEmit
        if ($LASTEXITCODE -ne 0) {
            Write-Error "npx tsc --noEmit failed (exit code $LASTEXITCODE)"
            exit $LASTEXITCODE
        }
        & npm run build
        if ($LASTEXITCODE -ne 0) {
            Write-Error "npm run build failed (exit code $LASTEXITCODE)"
            exit $LASTEXITCODE
        }
    }
    finally {
        Pop-Location
    }

    Write-Output "=== [3/5] Workspace hygiene check ==="
    & .\scripts\verify-hygiene.ps1
    if ($LASTEXITCODE -ne 0) {
        Write-Error "verify-hygiene.ps1 failed (exit code $LASTEXITCODE)"
        exit $LASTEXITCODE
    }

    Write-Output "=== [4/5] Strict privacy leak scan ==="
    $bannedPatterns = @(
        "willi",
        "williamferrara",
        "100.94.",
        "100.105.",
        "100.92.",
        "100.86.",
        "100.88.",
        "10.42.0.",
        "tail4dfa1f"
    )

    $skipDirs = @("\.git\", "\target\", "\node_modules\", "\.agents\", "\crash-reports\", "\dist\")
    $skipRelFiles = @(
        "scripts\release.ps1",
        "scripts\cluster-search.ps1",
        "AGENTS.md",
        "crates\client-app\AGENTS.md",
        "crates\client-app\GEMINI.md"
    )
    $binaryExts = @(".png", ".ico", ".exe", ".dll", ".pdb", ".rlib", ".lib", ".zip", ".gz", ".lock")

    $candidateFiles = Get-ChildItem -Path $repoRoot -Recurse -File -Force | Where-Object {
        $full = $_.FullName
        $rel = $full.Substring($repoRoot.Length + 1)

        foreach ($d in $skipDirs) {
            if ($full.IndexOf($d, [System.StringComparison]::OrdinalIgnoreCase) -ge 0) {
                return $false
            }
        }
        foreach ($sf in $skipRelFiles) {
            if ($rel.Equals($sf, [System.StringComparison]::OrdinalIgnoreCase)) {
                return $false
            }
        }
        if ($_.Name -like "*.bak" -or $_.Name -like "*.bak.*") {
            return $false
        }
        if ($binaryExts -contains $_.Extension.ToLowerInvariant()) {
            return $false
        }
        return $true
    }

    $leaks = [System.Collections.Generic.List[string]]::new()
    $scannedCount = 0
    foreach ($file in $candidateFiles) {
        $scannedCount++
        $rel = $file.FullName.Substring($repoRoot.Length + 1)
        $text = [System.IO.File]::ReadAllText($file.FullName, [System.Text.UTF8Encoding]::new($false))
        foreach ($pattern in $bannedPatterns) {
            if ($text.IndexOf($pattern, [System.StringComparison]::OrdinalIgnoreCase) -ge 0) {
                $leaks.Add("${rel}: matched '$pattern'")
            }
        }
    }

    if ($leaks.Count -gt 0) {
        Write-Output "PRIVACY SCAN FAILED ($($leaks.Count) matches across $scannedCount files):"
        foreach ($hit in $leaks) {
            Write-Output "  LEAK: $hit"
        }
        exit 1
    }
    Write-Output "Privacy scan PASSED: 0 leaked personal strings across $scannedCount eligible files."

    $pubDate = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
    $releaseBin = Join-Path $repoRoot "target\release\duke-link-client.exe"
    $debugBin = Join-Path $repoRoot "target\debug\duke-link-client.exe"
    $candidateBin = if (Test-Path $releaseBin) { $releaseBin } elseif (Test-Path $debugBin) { $debugBin } else { $null }

    if ($DryRun) {
        Write-Output "=== [5/5] DryRun manifest & checksum preview (no remote mutation) ==="
        if ($candidateBin) {
            $sha = (Get-FileHash -Path $candidateBin -Algorithm SHA256).Hash.ToLowerInvariant()
            Write-Output "Artifact SHA-256 ($candidateBin): $sha"
        } else {
            $confHash = (Get-FileHash -Path $tauriConfPath -Algorithm SHA256).Hash.ToLowerInvariant()
            Write-Output "No compiled binary found yet; tauri.conf.json SHA-256: $confHash"
        }

        Write-Output "Planned Pi 5 duke-portal upload targets ($PortalTarget):"
        Write-Output "  - /srv/duke-portal/releases/duke-link.exe"
        Write-Output "  - /srv/duke-portal/releases/duke-link.exe.sha256"
        Write-Output "  - /srv/duke-portal/releases/version.json"
        Write-Output "Planned updater manifest URL: $PortalUrl/api/version"
        Write-Output "Planned download URL:         $PortalUrl/download/duke-link.exe"
        Write-Output "Planned pub_date:             $pubDate"
        Write-Output "=== DryRun mode complete for tag $Tag (no release build, commit, push, or remote upload executed) ==="
        exit 0
    }

    Write-Output "=== [5/5] Building, signing, and publishing release $Tag to Pi 5 duke-portal ==="
    if (-not (Test-Path $SigningKeyPath)) {
        Write-Error "Tauri updater signing key not found at $SigningKeyPath. Generate with 'npx tauri signer generate -w $SigningKeyPath'."
        exit 1
    }
    $env:TAURI_SIGNING_PRIVATE_KEY = [System.IO.File]::ReadAllText($SigningKeyPath, [System.Text.UTF8Encoding]::new($false)).Trim()
    if (-not (Test-Path env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD)) {
        $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = ""
    }

    Get-Process -Name "duke-link-client" -ErrorAction SilentlyContinue | Stop-Process -Force

    Push-Location (Join-Path $repoRoot "crates\client-app")
    try {
        & npm run tauri -- build --bundles nsis
        if ($LASTEXITCODE -ne 0) {
            Write-Error "npm run tauri build failed (exit code $LASTEXITCODE)"
            exit $LASTEXITCODE
        }
    }
    finally {
        Pop-Location
    }

    $nsisDir = Join-Path $repoRoot "target\release\bundle\nsis"
    $nsisExe = Get-ChildItem -Path $nsisDir -Filter "*_${cargoVersion}_*-setup.exe" -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending |
        Select-Object -First 1
    if (-not $nsisExe) {
        $nsisExe = Get-ChildItem -Path $nsisDir -Filter "*-setup.exe" -ErrorAction SilentlyContinue |
            Sort-Object LastWriteTime -Descending |
            Select-Object -First 1
    }
    $uploadExe = if ($nsisExe) { $nsisExe.FullName } else { $releaseBin }
    if (-not (Test-Path $uploadExe)) {
        Write-Error "No release executable found under target\release\"
        exit 1
    }

    $sigPath = "$uploadExe.sig"
    $signature = ""
    if (Test-Path $sigPath) {
        $signature = [System.IO.File]::ReadAllText($sigPath, [System.Text.UTF8Encoding]::new($false)).Trim()
    }

    $sha256 = (Get-FileHash -Path $uploadExe -Algorithm SHA256).Hash.ToLowerInvariant()
    $tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("duke-release-" + [Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null
    try {
        $shaFile = Join-Path $tmpDir "duke-link.exe.sha256"
        $utf8NoBom = [System.Text.UTF8Encoding]::new($false)
        [System.IO.File]::WriteAllText($shaFile, "$sha256  duke-link.exe`n", $utf8NoBom)

        $manifestObj = [ordered]@{
            version   = $cargoVersion
            notes     = "Duke Link $Tag (Horizon MC 26.4.1)"
            pub_date  = $pubDate
            platforms = [ordered]@{
                "windows-x86_64" = [ordered]@{
                    signature = $signature
                    url       = "$PortalUrl/download/duke-link.exe"
                }
            }
        }
        $versionJsonPath = Join-Path $tmpDir "version.json"
        [System.IO.File]::WriteAllText($versionJsonPath, ($manifestObj | ConvertTo-Json -Depth 6), $utf8NoBom)

        Invoke-SafeSsh -Target $PortalTarget -Script "mkdir -p /srv/duke-portal/releases" | Out-Null
        Invoke-SafeScp -LocalPath $uploadExe -RemoteSpec "${PortalTarget}:/srv/duke-portal/releases/duke-link.exe.tmp"
        Invoke-SafeScp -LocalPath $shaFile -RemoteSpec "${PortalTarget}:/srv/duke-portal/releases/duke-link.exe.sha256.tmp"
        Invoke-SafeScp -LocalPath $versionJsonPath -RemoteSpec "${PortalTarget}:/srv/duke-portal/releases/version.json.tmp"
        $promoteScript = @'
set -euo pipefail
mv -f /srv/duke-portal/releases/duke-link.exe.tmp /srv/duke-portal/releases/duke-link.exe
mv -f /srv/duke-portal/releases/duke-link.exe.sha256.tmp /srv/duke-portal/releases/duke-link.exe.sha256
mv -f /srv/duke-portal/releases/version.json.tmp /srv/duke-portal/releases/version.json
'@
        Invoke-SafeSsh -Target $PortalTarget -Script $promoteScript | Out-Null
        Write-Output "Published duke-link.exe ($sha256) and version.json to $PortalTarget"
    }
    finally {
        Remove-Item $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
    }

    Write-Output "=== Release $Tag published successfully ==="
    exit 0
}
finally {
    Pop-Location
}
