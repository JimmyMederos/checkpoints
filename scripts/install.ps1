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
# (`ckpt --version`) before either is moved over an installed command. If a
# replacement fails, the installer rolls back the changes to both commands.
# The folder is added to the user PATH without rewriting existing entries.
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
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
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

function Move-InstallFile([string]$source, [string]$destination) {
    [IO.File]::Move($source, $destination)
}

function Replace-InstallFile([string]$source, [string]$destination, [string]$backup) {
    [IO.File]::Replace($source, $destination, $backup)
}

function Copy-InstallFile([string]$source, [string]$destination) {
    [IO.File]::Copy($source, $destination)
}

# ReplaceFile can fail after moving the destination aside, in either
# direction. Prefer the previous binary, but keep the command runnable
# even if only the new binary can be put back. A file held open without
# delete sharing cannot be moved but can still be copied, so each version
# is tried by move and then by copy; a copy leaves its source in place.
function Restore-MissingCommand($command) {
    $failures = @()
    try {
        Move-InstallFile $command.Backup $command.Final
        return
    } catch {
        $failures += $_.Exception.Message
    }
    try {
        Copy-InstallFile $command.Backup $command.Final
        return
    } catch {
        $failures += $_.Exception.Message
    }
    $newVersion = "$($command.Final) is the new version and may not match the other command. The previous version is at $($command.Backup)."
    try {
        Move-InstallFile $command.Staged $command.Final
        return "$newVersion $($failures -join ' ')"
    } catch {
        $failures += $_.Exception.Message
    }
    try {
        Copy-InstallFile $command.Staged $command.Final
        return "$newVersion $($failures -join ' ')"
    } catch {
        $failures += $_.Exception.Message
    }
    $command.KeepStaged = $true
    return "Could not put either version at $($command.Final). Check the previous version at $($command.Backup) and the new version at $($command.Staged). $($failures -join ' ')"
}

function Restore-InstalledCommands($commands) {
    foreach ($command in $commands) {
        if ($command.Replaced -and [IO.File]::Exists($command.Final)) {
            try {
                if ($command.HadOriginal) {
                    Replace-InstallFile $command.Backup $command.Final $command.Staged
                } else {
                    [IO.File]::Delete($command.Final)
                }
            } catch {
                if ([IO.File]::Exists($command.Final)) {
                    $command.KeepStaged = $true
                    "Could not restore $($command.Final); the installed commands may differ. Check the backup at $($command.Backup) and staged file at $($command.Staged). $($_.Exception.Message)"
                }
            }
        }
        if ($command.HadOriginal -and -not [IO.File]::Exists($command.Final)) {
            Restore-MissingCommand $command
        }
    }
}

function Install-Ckpt {
    $repo = if ($env:CKPT_REPO) { $env:CKPT_REPO } else { 'JimmyMederos/checkpoints' }
    $dir = if ($env:CKPT_INSTALL_DIR) { $env:CKPT_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\ckpt\bin' }

    # Only an x86-64 build is published; Windows 11 on Arm runs it emulated.
    # A 32-bit PowerShell names its own processor there and the machine's in
    # PROCESSOR_ARCHITEW6432.
    $arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
    if ($arch -ne 'AMD64' -and $arch -ne 'ARM64') {
        throw "ckpt install: no release build for the $arch processor; build from source (README, Install)"
    }
    $name = 'ckpt-x86_64-pc-windows-msvc'

    $tmp = Join-Path ([IO.Path]::GetTempPath()) ("ckpt-install-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $tmp | Out-Null
    $commands = @()
    $installLock = $null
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
        $names = 'ckpt.exe', 'checkpoint-recover.exe'
        foreach ($cmd in $names) {
            if (-not [IO.File]::Exists((Join-Path $from $cmd))) {
                throw "ckpt install: the archive has no $cmd in it; nothing was installed"
            }
        }

        # Stage each command beside its final name, under a name no other
        # run uses, then run the new ckpt before anything is replaced.
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        $suffix = [Guid]::NewGuid().ToString('N')
        foreach ($cmd in $names) {
            $src = Join-Path $from $cmd
            $part = Join-Path $dir ".$cmd.$suffix.installing.exe"
            $commands += [pscustomobject]@{
                Name = $cmd
                Staged = $part
                Final = Join-Path $dir $cmd
                Backup = Join-Path $dir "$cmd.old-$suffix"
                HadOriginal = $false
                Replaced = $false
                KeepStaged = $false
            }
            Copy-Item -LiteralPath $src -Destination $part
        }
        $installed = & (Join-Path $dir ".ckpt.exe.$suffix.installing.exe") --version 2>&1
        if ($LASTEXITCODE -ne 0) {
            throw "ckpt install: the downloaded ckpt does not run on this system ($installed); nothing was installed"
        }
        $lockPath = Join-Path $dir '.ckpt-install.lock'
        try {
            $installLock = [IO.FileStream]::new($lockPath, [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite,
                [IO.FileShare]::None, 4096, [IO.FileOptions]::DeleteOnClose)
        } catch {
            throw "ckpt install: could not lock $dir for installation. $($_.Exception.Message)"
        }
        foreach ($command in $commands) {
            if (Test-Path -LiteralPath $command.Final -PathType Container) {
                throw "ckpt install: $($command.Final) is a directory; move it away and run the installer again. Nothing was installed"
            }
        }
        try {
            foreach ($command in $commands) {
                $command.HadOriginal = [IO.File]::Exists($command.Final)
                if ($command.HadOriginal) {
                    Replace-InstallFile $command.Staged $command.Final $command.Backup
                } else {
                    Move-InstallFile $command.Staged $command.Final
                }
                $command.Replaced = $true
            }
        } catch {
            $failure = "ckpt install: could not replace $($command.Final). $($_.Exception.Message)"
            $rollbackErrors = @(Restore-InstalledCommands $commands)
            $outcome = if ($rollbackErrors.Count) { "Rollback incomplete. $($rollbackErrors -join ' ')" } else { 'Previous installation restored.' }
            throw "$failure $outcome"
        }
        # A previous run may have left a backup while the old executable was
        # in use. Clean these up only once the new installation is complete.
        foreach ($command in $commands) {
            $backupPattern = '^' + [regex]::Escape($command.Name) + '\.old-[0-9a-f]{32}$'
            foreach ($backup in Get-ChildItem -LiteralPath $dir -Filter "$($command.Name).old-*" -File -Force) {
                if ($backup.Name -cnotmatch $backupPattern) { continue }
                try {
                    Remove-Item -LiteralPath $backup.FullName -Force
                } catch {
                    Write-Warning "Could not remove backup $($backup.FullName). The next install will retry."
                }
            }
        }
        Write-Host "ckpt install: installed $installed in $dir"

        if ($env:CKPT_NO_PATH -ne '1') {
            if (Add-ToUserPath $dir) {
                Write-Host "ckpt install: added $dir to your user PATH; open a new terminal to use ckpt"
            }
        }
    } finally {
        foreach ($command in $commands) {
            if (-not $command.KeepStaged) {
                Remove-Item -LiteralPath $command.Staged -Force -ErrorAction SilentlyContinue
            }
        }
        if ($null -ne $installLock) { $installLock.Dispose() }
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Install-Ckpt
