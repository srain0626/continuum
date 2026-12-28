# Continuum One-Command Installer (Windows PowerShell 5.1+)
# Local clone:  .\install.ps1
# Remote install: irm https://raw.githubusercontent.com/srain0626/continuum/main/install.ps1 | iex
param(
    [switch]$Rebuild,
    [switch]$FromSource,
    [string]$Version = "latest",
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$ForwardArgs
)

$ErrorActionPreference = "Stop"
$Repo = "srain0626/continuum"
$Asset = "continuum-{0}-x86_64-pc-windows-msvc.exe"
$TempDir = $null

try {
    $LocalManifest = if ($PSScriptRoot) { Join-Path $PSScriptRoot "Cargo.toml" } else { $null }
    $Exe = $null

    if ($LocalManifest -and (Test-Path $LocalManifest)) {
        $RelExe = Join-Path $PSScriptRoot "target\release\continuum.exe"
        if (-not $Rebuild -and -not $FromSource -and (Test-Path $RelExe)) {
            $Exe = $RelExe
        } else {
            Write-Host "[continuum install] Building pure-Rust binary from local source..."
            & cargo build --release --manifest-path $LocalManifest
            if ($LASTEXITCODE -ne 0) {
                throw "cargo build --release failed (exit=$LASTEXITCODE)"
            }
            $Exe = $RelExe
        }
    } else {
        $TempDir = Join-Path $env:TEMP ("continuum-install-" + [guid]::NewGuid().ToString("N"))
        New-Item -ItemType Directory -Force -Path $TempDir | Out-Null

        if (-not $FromSource) {
            try {
                $ApiUrl = if ($Version -eq "latest") {
                    "https://api.github.com/repos/$Repo/releases/latest"
                } else {
                    "https://api.github.com/repos/$Repo/releases/tags/$Version"
                }
                Write-Host "[continuum install] Checking GitHub Release ($Version)..."
                $Rel = Invoke-RestMethod -Uri $ApiUrl -Headers @{ "User-Agent" = "continuum-installer" } -TimeoutSec 15
                $Tag = $Rel.tag_name
                $AssetName = $Asset -f $Tag
                $BinObj = $Rel.assets | Where-Object { $_.name -eq $AssetName } | Select-Object -First 1
                $SumObj = $Rel.assets | Where-Object { $_.name -eq "SHA256SUMS" } | Select-Object -First 1

                if ($BinObj -and $SumObj) {
                    $DlExe = Join-Path $TempDir $AssetName
                    $DlSum = Join-Path $TempDir "SHA256SUMS"
                    Write-Host "[continuum install] Downloading $AssetName..."
                    Invoke-WebRequest -Uri $BinObj.browser_download_url -OutFile $DlExe -UseBasicParsing
                    Invoke-WebRequest -Uri $SumObj.browser_download_url -OutFile $DlSum -UseBasicParsing

                    $Expected = $null
                    foreach ($line in Get-Content $DlSum) {
                        if ($line -match '^\s*([0-9a-fA-F]{64})\s+\*?(.+?)\s*$') {
                            if ($Matches[2] -eq $AssetName) {
                                $Expected = $Matches[1].ToLower()
                                break
                            }
                        }
                    }
                    if (-not $Expected) {
                        throw "SHA256SUMS missing entry for $AssetName"
                    }
                    $Actual = (Get-FileHash -Path $DlExe -Algorithm SHA256).Hash.ToLower()
                    if ($Actual -ne $Expected) {
                        throw "SHA-256 mismatch for $AssetName (expected $Expected, got $Actual)"
                    }
                    Write-Host "[continuum install] SHA-256 verified ($Actual)"
                    $Exe = $DlExe
                }
            } catch {
                Write-Host "[continuum install] Prebuilt release unavailable ($($_.Exception.Message)); falling back to source build."
            }
        }

        if (-not $Exe) {
            if (-not (Get-Command git -ErrorAction SilentlyContinue)) {
                throw "git is required for source fallback build"
            }
            if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
                throw "cargo (Rust toolchain) is required for source fallback build"
            }
            $SrcDir = Join-Path $TempDir "src"
            Write-Host "[continuum install] Cloning https://github.com/$Repo.git..."
            & git clone --depth 1 "https://github.com/$Repo.git" $SrcDir
            if ($LASTEXITCODE -ne 0) { throw "git clone failed" }
            & cargo build --release --manifest-path (Join-Path $SrcDir "Cargo.toml")
            if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed" }
            $Exe = Join-Path $SrcDir "target\release\continuum.exe"
        }
    }

    & $Exe install --yes @ForwardArgs
    if ($LASTEXITCODE -ne 0) {
        exit $LASTEXITCODE
    }

    $InstallBin = Join-Path $env:LOCALAPPDATA "Continuum\bin"
    if ((Test-Path $InstallBin) -and -not (($env:Path -split ';') -contains $InstallBin)) {
        $env:Path = "$env:Path;$InstallBin"
        Write-Host "[continuum install] Added $InstallBin to current session PATH (restart terminal for other windows)."
    }
} finally {
    if ($TempDir -and (Test-Path $TempDir)) {
        Remove-Item -Recurse -Force $TempDir -ErrorAction SilentlyContinue
    }
}
