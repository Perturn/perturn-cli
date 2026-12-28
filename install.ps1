# Perturn CLI installer for Windows (PowerShell 5.1 and PowerShell 7+).
# Usage:
#   irm https://raw.githubusercontent.com/Perturn/perturn-cli/main/install.ps1 | iex
#
# Environment overrides:
#   $env:PERTURN_VERSION      Release version to install (e.g. "0.2.0" or "v0.2.0"; default: latest)
#   $env:PERTURN_INSTALL_DIR  Destination directory for perturn.exe (default: "$env:LOCALAPPDATA\Perturn\bin")

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Install-Perturn {
    [Net.ServicePointManager]::SecurityProtocol = `
        [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $repo = 'Perturn/perturn-cli'
    $archiveName = 'perturn-x86_64-pc-windows-msvc.zip'
    $checksumsName = 'SHA256SUMS.txt'
    $headers = @{
        'User-Agent' = 'perturn-installer'
        'Accept'     = 'application/vnd.github+json'
    }

    if (-not [string]::IsNullOrWhiteSpace($env:PERTURN_VERSION)) {
        $rawVersion = $env:PERTURN_VERSION.Trim()
        if ($rawVersion.StartsWith('v') -or $rawVersion.StartsWith('V')) {
            $rawVersion = $rawVersion.Substring(1)
        }
        if ([string]::IsNullOrWhiteSpace($rawVersion) -or $rawVersion -match '[/\\\s]|\.\.') {
            throw "Invalid PERTURN_VERSION: '$($env:PERTURN_VERSION)'"
        }
        $tag = "v$rawVersion"
    } else {
        $latestUrl = "https://api.github.com/repos/$repo/releases/latest"
        $release = Invoke-RestMethod -Uri $latestUrl -Headers $headers -UseBasicParsing
        if (-not $release -or [string]::IsNullOrWhiteSpace($release.tag_name)) {
            throw "Could not determine latest release tag from $latestUrl"
        }
        $tag = $release.tag_name.Trim()
    }

    $installDir = if (-not [string]::IsNullOrWhiteSpace($env:PERTURN_INSTALL_DIR)) {
        $env:PERTURN_INSTALL_DIR.Trim()
    } else {
        Join-Path $env:LOCALAPPDATA 'Perturn\bin'
    }

    $baseUrl = "https://github.com/$repo/releases/download/$tag"
    $archiveUrl = "$baseUrl/$archiveName"
    $checksumsUrl = "$baseUrl/$checksumsName"

    $tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("perturn-install-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null

    try {
        $archivePath = Join-Path $tmpDir $archiveName
        $checksumsPath = Join-Path $tmpDir $checksumsName
        $extractDir = Join-Path $tmpDir 'extract'

        Write-Host "Downloading perturn $tag ($archiveName)..."
        Invoke-WebRequest -Uri $checksumsUrl -OutFile $checksumsPath -Headers $headers -UseBasicParsing
        Invoke-WebRequest -Uri $archiveUrl -OutFile $archivePath -Headers $headers -UseBasicParsing

        $expectedHash = $null
        foreach ($line in Get-Content -LiteralPath $checksumsPath) {
            $trimmed = $line.Trim()
            if ([string]::IsNullOrEmpty($trimmed) -or $trimmed.StartsWith('#')) {
                continue
            }
            if ($trimmed -match '^([0-9a-fA-F]{64})\s+\*?(.+)$') {
                $hashCandidate = $Matches[1].ToLowerInvariant()
                $entryPath = $Matches[2].Trim()
                $leafName = Split-Path -Path $entryPath -Leaf
                if ($entryPath -eq $archiveName -or $leafName -eq $archiveName) {
                    $expectedHash = $hashCandidate
                    break
                }
            }
        }

        if (-not $expectedHash) {
            throw "SHA-256 entry for '$archiveName' not found in $checksumsName"
        }

        $actualHash = (Get-FileHash -LiteralPath $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actualHash -ne $expectedHash) {
            throw "SHA-256 checksum mismatch for '$archiveName': expected $expectedHash, got $actualHash"
        }
        Write-Host "Verified SHA-256 checksum ($actualHash)."

        New-Item -ItemType Directory -Path $extractDir -Force | Out-Null
        Expand-Archive -LiteralPath $archivePath -DestinationPath $extractDir -Force

        $extractedBin = Join-Path $extractDir 'perturn.exe'
        if (-not (Test-Path -LiteralPath $extractedBin -PathType Leaf)) {
            $found = Get-ChildItem -LiteralPath $extractDir -Filter 'perturn.exe' -Recurse -File | Select-Object -First 1
            if ($found) {
                $extractedBin = $found.FullName
            }
        }

        if (-not (Test-Path -LiteralPath $extractedBin -PathType Leaf) -or (Get-Item -LiteralPath $extractedBin).Length -eq 0) {
            throw "Extracted archive did not contain a non-empty perturn.exe binary"
        }

        New-Item -ItemType Directory -Path $installDir -Force | Out-Null
        $destBin = Join-Path $installDir 'perturn.exe'
        $backupBin = "$destBin.old"
        $stagedBin = Join-Path $installDir (".perturn-install-" + [Guid]::NewGuid().ToString('N') + ".exe")

        Copy-Item -LiteralPath $extractedBin -Destination $stagedBin -Force
        $movedExisting = $false

        try {
            if (Test-Path -LiteralPath $destBin -PathType Leaf) {
                if (Test-Path -LiteralPath $backupBin -PathType Leaf) {
                    Remove-Item -LiteralPath $backupBin -Force -ErrorAction SilentlyContinue
                }
                Move-Item -LiteralPath $destBin -Destination $backupBin -Force
                $movedExisting = $true
            }

            Move-Item -LiteralPath $stagedBin -Destination $destBin -Force
        } catch {
            if ($movedExisting -and (Test-Path -LiteralPath $backupBin -PathType Leaf) -and -not (Test-Path -LiteralPath $destBin -PathType Leaf)) {
                try {
                    Move-Item -LiteralPath $backupBin -Destination $destBin -Force
                } catch {
                    Write-Warning "Failed to roll back $backupBin to $destBin`: $_"
                }
            }
            if (Test-Path -LiteralPath $stagedBin -PathType Leaf) {
                Remove-Item -LiteralPath $stagedBin -Force -ErrorAction SilentlyContinue
            }
            throw
        }

        if ($movedExisting -and (Test-Path -LiteralPath $backupBin -PathType Leaf)) {
            Remove-Item -LiteralPath $backupBin -Force -ErrorAction SilentlyContinue
        }

        Write-Host "Installed perturn $tag to $destBin"

        $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
        $normalizedInstallDir = $installDir.TrimEnd('\', '/')
        $pathEntries = @()
        if (-not [string]::IsNullOrWhiteSpace($userPath)) {
            $pathEntries = $userPath -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
        }

        $alreadyInPath = $false
        foreach ($entry in $pathEntries) {
            if ($entry.Trim().TrimEnd('\', '/') -ieq $normalizedInstallDir) {
                $alreadyInPath = $true
                break
            }
        }

        if (-not $alreadyInPath) {
            $newUserPath = if ([string]::IsNullOrWhiteSpace($userPath)) {
                $installDir
            } else {
                "$($userPath.TrimEnd(';'));$installDir"
            }
            [Environment]::SetEnvironmentVariable('Path', $newUserPath, 'User')
            $env:Path = "$installDir;$env:Path"
            Write-Host "Added $installDir to your User PATH. Restart your terminal to use 'perturn' in new sessions."
        }
    } finally {
        if (Test-Path -LiteralPath $tmpDir) {
            Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}

Install-Perturn
