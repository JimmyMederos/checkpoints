# Install ckpt on Windows from a GitHub release:
#
#   powershell -ExecutionPolicy Bypass -c "irm https://github.com/JimmyMederos/checkpoints/releases/latest/download/install.ps1 | iex"
#
# Settings, all optional, from the environment:
#   CKPT_VERSION      a release such as 0.1.0 (default: the latest release)
#   CKPT_INSTALL_DIR  where the commands go (default: %LOCALAPPDATA%\Programs\ckpt\bin)
#   CKPT_REPO         owner/name of the GitHub repository to download from
#   CKPT_ARCHIVE      install from this local .zip instead of downloading
#                     (no checksum to compare against; for testing)
#   CKPT_NO_PATH      set to 1 to leave the user PATH alone
#
# It installs ckpt.exe and checkpoint-recover.exe, after checking the archive
# against the release's SHA256SUMS, and adds the folder to the user PATH.
# Nothing needs administrator rights. Works in Windows PowerShell 5.1 and
# PowerShell 7.

$ErrorActionPreference = 'Stop'

function Install-Ckpt {
    $repo = if ($env:CKPT_REPO) { $env:CKPT_REPO } else { 'JimmyMederos/checkpoints' }
    $dir = if ($env:CKPT_INSTALL_DIR) { $env:CKPT_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\ckpt\bin' }

    # Only an x86-64 build is published; Windows 11 on Arm runs it emulated.
    $arch = $env:PROCESSOR_ARCHITECTURE
    if ($arch -ne 'AMD64' -and $arch -ne 'ARM64') {
        throw "ckpt install: no release build for the $arch processor; build from source (README, Install)"
    }
    $name = 'ckpt-x86_64-pc-windows-msvc'

    $tmp = Join-Path ([IO.Path]::GetTempPath()) ("ckpt-install-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        $zip = Join-Path $tmp "$name.zip"
        if ($env:CKPT_ARCHIVE) {
            Write-Host "ckpt install: installing from $env:CKPT_ARCHIVE (local archive, not checked against a release)"
            Copy-Item -LiteralPath $env:CKPT_ARCHIVE -Destination $zip
        } else {
            [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
            $version = if ($env:CKPT_VERSION) { $env:CKPT_VERSION } else { 'latest' }
            $base = if ($version -eq 'latest') {
                "https://github.com/$repo/releases/latest/download"
            } elseif ($version.StartsWith('v')) {
                "https://github.com/$repo/releases/download/$version"
            } else {
                "https://github.com/$repo/releases/download/v$version"
            }
            Write-Host "ckpt install: downloading $name from $base"
            $sums = Join-Path $tmp 'SHA256SUMS'
            Invoke-WebRequest -UseBasicParsing -Uri "$base/$name.zip" -OutFile $zip
            Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS" -OutFile $sums
            $want = $null
            foreach ($line in Get-Content -LiteralPath $sums) {
                $fields = $line -split '\s+', 2
                if ($fields.Count -eq 2 -and $fields[1].TrimStart('*') -eq "$name.zip") { $want = $fields[0].ToLowerInvariant() }
            }
            if (-not $want) { throw "ckpt install: SHA256SUMS does not list $name.zip" }
            $got = (Get-FileHash -Algorithm SHA256 -LiteralPath $zip).Hash.ToLowerInvariant()
            if ($want -ne $got) {
                throw "ckpt install: checksum mismatch for $name.zip (expected $want, got $got); nothing was installed"
            }
        }

        $unpacked = Join-Path $tmp 'unpacked'
        Expand-Archive -LiteralPath $zip -DestinationPath $unpacked
        $from = Join-Path $unpacked $name
        if (-not (Test-Path -LiteralPath (Join-Path $from 'ckpt.exe'))) { throw "ckpt install: the archive has no ckpt.exe in it" }

        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        foreach ($cmd in 'ckpt.exe', 'checkpoint-recover.exe') {
            $src = Join-Path $from $cmd
            if (Test-Path -LiteralPath $src) {
                Copy-Item -LiteralPath $src -Destination (Join-Path $dir $cmd) -Force
            }
        }
        $installed = & (Join-Path $dir 'ckpt.exe') --version
        Write-Host "ckpt install: installed $installed in $dir"

        if ($env:CKPT_NO_PATH -ne '1') {
            $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
            $parts = if ($userPath) { $userPath -split ';' } else { @() }
            if ($parts -notcontains $dir) {
                $newPath = (@($parts | Where-Object { $_ }) + $dir) -join ';'
                [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
                Write-Host "ckpt install: added $dir to your user PATH; open a new terminal to use ckpt"
            }
        }
    } finally {
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Install-Ckpt
