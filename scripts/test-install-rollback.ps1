$ErrorActionPreference = 'Stop'

# Load the installer functions without running the installer. Only the two
# file operations below are replaced by the fixture.
$tokens = $null
$parseErrors = $null
$installer = [Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot 'install.ps1'), [ref]$tokens, [ref]$parseErrors)
if ($parseErrors.Count) { throw "Could not parse installer: $parseErrors" }
foreach ($statement in $installer.EndBlock.Statements) {
    if ($statement -is [Management.Automation.Language.FunctionDefinitionAst]) {
        . ([scriptblock]::Create($statement.Extent.Text))
    }
}

function Replace-InstallFile([string]$source, [string]$destination, [string]$backup) {
    if ($script:nativeError -eq 1177) {
        [IO.File]::Move($destination, $backup)
    }
    throw [ComponentModel.Win32Exception]::new($script:nativeError)
}

function Move-InstallFile([string]$source, [string]$destination) {
    if ($source -in $script:blockedMoves) {
        throw [ComponentModel.Win32Exception]::new(32)
    }
    [IO.File]::Move($source, $destination)
}

function Test-Recovery([int]$code, [string]$expected, [switch]$reverse, [switch]$blockBackup, [switch]$blockStaged) {
    $dir = Join-Path ([IO.Path]::GetTempPath()) ("ckpt-rollback-test-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $dir | Out-Null
    try {
        $command = [pscustomobject]@{
            Final = Join-Path $dir 'ckpt.exe'
            Staged = Join-Path $dir 'ckpt.exe.staged'
            Backup = Join-Path $dir 'ckpt.exe.backup'
            HadOriginal = $true
            Replaced = [bool]$reverse
            KeepStaged = $false
        }
        [IO.File]::WriteAllText($command.Final, 'old')
        [IO.File]::WriteAllText($command.Staged, 'new')
        $script:nativeError = $code
        $script:blockedMoves = @()
        if ($blockBackup) { $script:blockedMoves += $command.Backup }
        if ($blockStaged) { $script:blockedMoves += $command.Staged }

        if ($reverse) {
            # The companion failed after ckpt was successfully replaced.
            [IO.File]::Replace($command.Staged, $command.Final, $command.Backup)
        } else {
            try {
                Replace-InstallFile $command.Staged $command.Final $command.Backup
                throw 'The forward failure fixture did not fire'
            } catch [ComponentModel.Win32Exception] {
                if ($_.Exception.NativeErrorCode -ne $code) { throw }
            }
        }

        $errors = @(Restore-InstalledCommands @($command))
        $details = $errors -join ' '
        $actual = if ([IO.File]::Exists($command.Final)) { [IO.File]::ReadAllText($command.Final) } else { 'missing' }
        if ($actual -cne $expected -or ($errors.Count -eq 0) -ne ($expected -eq 'old')) {
            throw "Error $code (reverse=$reverse, backup blocked=$blockBackup, staged blocked=$blockStaged) left '$actual', expected '$expected'. $details"
        }
        if ($expected -eq 'new' -and -not $details.Contains($command.Backup)) {
            throw 'Incomplete rollback did not report the backup path'
        }
        if ($expected -eq 'missing') {
            if (-not $command.KeepStaged -or -not $details.Contains($command.Backup) -or -not $details.Contains($command.Staged) -or
                [IO.File]::ReadAllText($command.Backup) -cne 'old' -or [IO.File]::ReadAllText($command.Staged) -cne 'new') {
                throw 'Failed recovery did not retain and report both versions'
            }
        }
    } finally {
        Remove-Item -LiteralPath $dir -Recurse -Force
    }
}

foreach ($code in 1175, 1176) {
    Test-Recovery -Code $code -Expected old
    Test-Recovery -Code $code -Expected new -Reverse
}
Test-Recovery -Code 1177 -Expected old
Test-Recovery -Code 1177 -Expected old -Reverse
Test-Recovery -Code 1177 -Expected new -BlockBackup
Test-Recovery -Code 1177 -Expected new -Reverse -BlockBackup
Test-Recovery -Code 1177 -Expected missing -Reverse -BlockBackup -BlockStaged
Write-Host 'Installer rollback failure fixtures passed'
