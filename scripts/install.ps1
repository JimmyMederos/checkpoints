# Install ckpt on Windows from a GitHub release:
#
#   powershell -ExecutionPolicy Bypass -c "irm https://github.com/JimmyMederos/checkpoints/releases/latest/download/install.ps1 | iex"
#
# Settings, all optional, from the environment:
#   CKPT_VERSION      a release such as 0.1.0 (default: the latest release)
#   CKPT_INSTALL_DIR  where the commands go (default: %LOCALAPPDATA%\Programs\ckpt\bin)
#   CKPT_REPO         owner/name of the GitHub repository to download from
#   CKPT_ARCHIVE      install from this local .zip instead of downloading;
#   CKPT_SHA256SUMS   it must come with this local SHA256SUMS file listing it
#   CKPT_NO_PATH      set to 1 to leave the user PATH alone
#
# The archive is always checked against a SHA256SUMS listing before it is
# unpacked. The new commands are copied beside the old ones and run once
# (`ckpt --version`); only when that works are they moved over the installed
# ones, so a failed install leaves the previous one as it was. The folder is
# added to the user PATH without rewriting the entries already there.
# Nothing needs administrator rights. Works in Windows PowerShell 5.1 and
# PowerShell 7.

$ErrorActionPreference = 'Stop'

function Get-ListedDigest([string]$sums, [string]$file) {
    $found = @()
    foreach ($line in Get-Content -LiteralPath $sums) {
        $fields = $line -split '\s+', 2
        if ($fields.Count -eq 2 -and $fields[1].TrimStart('*') -eq $file) { $found += $fields[0].ToLowerInvariant() }
    }
    if ($found.Count -ne 1) { throw "ckpt install: SHA256SUMS lists $file $($found.Count) times, not once; nothing was installed" }
    if ($found[0] -notmatch '^[0-9a-f]{64}$') { throw "ckpt install: SHA256SUMS has no valid digest for $file; nothing was installed" }
    return $found[0]
}

# Compare PATH entries the way Windows resolves them: expanded, without a
# trailing separator, ignoring case.
function Get-PathKey([string]$entry) {
    return [Environment]::ExpandEnvironmentVariables($entry).TrimEnd('\').ToLowerInvariant()
}

function Add-ToUserPath([string]$dir) {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
    try {
        # The raw value, %VARIABLES% unexpanded, and its registry type, so
        # the existing entries are written back exactly as they were.
        $raw = $key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $kind = if ($key.GetValueNames() -contains 'Path') { $key.GetValueKind('Path') } else { [Microsoft.Win32.RegistryValueKind]::ExpandString }
        $want = Get-PathKey $dir
        foreach ($entry in ($raw -split ';')) {
            if ($entry -and (Get-PathKey $entry) -eq $want) { return $false }
        }
        $new = if ($raw) { $raw.TrimEnd(';') + ';' + $dir } else { $dir }
        if ($kind -ne [Microsoft.Win32.RegistryValueKind]::String) { $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString }
        $key.SetValue('Path', $new, $kind)
    } finally {
        $key.Close()
    }
    Send-EnvironmentChanged
    return $true
}

# Tell running programs (Explorer, so new terminals) that the user
# environment changed, without creating or removing any variable: a
# WM_SETTINGCHANGE "Environment" broadcast, as SetEnvironmentVariable does.
function Send-EnvironmentChanged {
    if (-not ('CkptInstall.Native' -as [type])) {
        Add-Type -Namespace CkptInstall -Name Native -MemberDefinition @'
[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint msg, UIntPtr wParam, string lParam, uint flags, uint timeout, out UIntPtr result);
'@
    }
    $result = [UIntPtr]::Zero
    # HWND_BROADCAST, WM_SETTINGCHANGE, SMTO_ABORTIFHUNG, 5 s per window.
    [void][CkptInstall.Native]::SendMessageTimeout([IntPtr]0xffff, 0x1A, [UIntPtr]::Zero, 'Environment', 2, 5000, [ref]$result)
}

# Put a staged file at its final name. An existing command is swapped in
# one ReplaceFile call, so the working one stays until the new one is in
# place (Move-Item -Force deletes the destination first). A first install
# is a plain rename, which fails rather than overwrite a racing install.
function Set-StagedFile([string]$staged, [string]$final) {
    if (Test-Path -LiteralPath $final -PathType Container) {
        throw "ckpt install: $final is a directory; move it away and run the installer again"
    }
    if (Test-Path -LiteralPath $final) {
        [IO.File]::Replace($staged, $final, [NullString]::Value)
    } else {
        [IO.File]::Move($staged, $final)
    }
}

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
    $staged = @()
    try {
        $zip = Join-Path $tmp "$name.zip"
        $sums = Join-Path $tmp 'SHA256SUMS'
        if ($env:CKPT_ARCHIVE) {
            if (-not $env:CKPT_SHA256SUMS) { throw "ckpt install: CKPT_ARCHIVE needs CKPT_SHA256SUMS, a SHA256SUMS file that lists it" }
            Write-Host "ckpt install: installing from $env:CKPT_ARCHIVE"
            Copy-Item -LiteralPath $env:CKPT_ARCHIVE -Destination $zip
            Copy-Item -LiteralPath $env:CKPT_SHA256SUMS -Destination $sums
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
            Invoke-WebRequest -UseBasicParsing -Uri "$base/$name.zip" -OutFile $zip
            Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS" -OutFile $sums
        }
        $want = Get-ListedDigest $sums "$name.zip"
        $got = (Get-FileHash -Algorithm SHA256 -LiteralPath $zip).Hash.ToLowerInvariant()
        if ($want -ne $got) {
            throw "ckpt install: checksum mismatch for $name.zip (expected $want, got $got); nothing was installed"
        }

        $unpacked = Join-Path $tmp 'unpacked'
        Expand-Archive -LiteralPath $zip -DestinationPath $unpacked
        $from = Join-Path $unpacked $name
        if (-not (Test-Path -LiteralPath (Join-Path $from 'ckpt.exe'))) { throw "ckpt install: the archive has no ckpt.exe in it" }

        # Stage each command beside its final name, under a name no other
        # run uses, then run the new ckpt before anything is replaced.
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        $suffix = [Guid]::NewGuid().ToString('N')
        $commands = @()
        foreach ($cmd in 'ckpt.exe', 'checkpoint-recover.exe') {
            $src = Join-Path $from $cmd
            if (Test-Path -LiteralPath $src) {
                $part = Join-Path $dir ".$cmd.$suffix.installing.exe"
                Copy-Item -LiteralPath $src -Destination $part
                $staged += $part
                $commands += $cmd
            }
        }
        $installed = & (Join-Path $dir ".ckpt.exe.$suffix.installing.exe") --version 2>&1
        if ($LASTEXITCODE -ne 0) {
            throw "ckpt install: the downloaded ckpt does not run on this system ($installed); nothing was installed"
        }
        foreach ($cmd in $commands) {
            if (Test-Path -LiteralPath (Join-Path $dir $cmd) -PathType Container) {
                throw "ckpt install: $(Join-Path $dir $cmd) is a directory; move it away and run the installer again. Nothing was installed"
            }
        }
        foreach ($cmd in $commands) {
            Set-StagedFile (Join-Path $dir ".$cmd.$suffix.installing.exe") (Join-Path $dir $cmd)
        }
        $staged = @()
        Write-Host "ckpt install: installed $installed in $dir"

        if ($env:CKPT_NO_PATH -ne '1') {
            if (Add-ToUserPath $dir) {
                Write-Host "ckpt install: added $dir to your user PATH; open a new terminal to use ckpt"
            }
        }
    } finally {
        foreach ($part in $staged) { Remove-Item -LiteralPath $part -Force -ErrorAction SilentlyContinue }
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Install-Ckpt
