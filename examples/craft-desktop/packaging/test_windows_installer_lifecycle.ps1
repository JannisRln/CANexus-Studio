param(
    [Parameter(Mandatory = $true)]
    [string] $SetupPath,
    [Parameter(Mandatory = $true)]
    [string] $StagePath,
    [ValidateRange(1, 120)]
    [int] $TimeoutSeconds = 30
)

$ErrorActionPreference = 'Stop'

function Invoke-BoundedInstallerProcess {
    param(
        [Parameter(Mandatory = $true)]
        [string] $FilePath,
        [string] $ArgumentList,
        [Parameter(Mandatory = $true)]
        [int] $TimeoutSeconds,
        [Parameter(Mandatory = $true)]
        [string] $Description
    )

    $process = Start-Process -FilePath $FilePath -ArgumentList $ArgumentList -PassThru -WindowStyle Hidden
    try {
        if (-not $process.WaitForExit($TimeoutSeconds * 1000)) {
            try {
                $process.Kill()
            }
            catch [System.InvalidOperationException] {
                # The child exited between the timeout check and Kill().
            }
            if (-not $process.WaitForExit(5000)) {
                throw "$Description timed out and could not be reaped after termination."
            }
            throw "$Description did not finish within $TimeoutSeconds seconds."
        }
        $process.Refresh()
        if ($process.ExitCode -ne 0) {
            throw "$Description exited with code $($process.ExitCode)."
        }
        return $process.ExitCode
    }
    finally {
        $process.Dispose()
    }
}

$setup = (Resolve-Path -LiteralPath $SetupPath).Path
$stage = (Resolve-Path -LiteralPath $StagePath).Path
if (-not (Test-Path -LiteralPath $setup -PathType Leaf)) {
    throw "Windows setup executable does not exist: $setup"
}
if (-not (Test-Path -LiteralPath $stage -PathType Container)) {
    throw "Windows staging directory does not exist: $stage"
}
if ([string]::IsNullOrWhiteSpace($env:RUNNER_TEMP) -or
    -not (Test-Path -LiteralPath $env:RUNNER_TEMP -PathType Container)) {
    throw 'RUNNER_TEMP must name an existing per-job temporary directory.'
}

$runnerTemp = [System.IO.Path]::GetFullPath($env:RUNNER_TEMP)
$testRoot = Join-Path $runnerTemp ("CANexus Studio installer lifecycle " + [guid]::NewGuid().ToString('N'))
$installPath = Join-Path $testRoot 'per-user-install'
$stagedFiles = @(Get-ChildItem -LiteralPath $stage -File -Recurse)
if ($stagedFiles.Count -eq 0) {
    throw "Windows staging directory contains no files: $stage"
}

try {
    New-Item -ItemType Directory -Path $testRoot | Out-Null
    $installArguments = "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /DIR=`"$installPath`""
    [void] (Invoke-BoundedInstallerProcess -FilePath $setup -ArgumentList $installArguments `
        -TimeoutSeconds $TimeoutSeconds -Description 'Per-user installer')

    $application = Join-Path $installPath 'canexus-studio.exe'
    if (-not (Test-Path -LiteralPath $application -PathType Leaf)) {
        throw 'Per-user install did not create canexus-studio.exe.'
    }
    $uninstallers = @(Get-ChildItem -LiteralPath $installPath -Filter 'unins*.exe' -File)
    if ($uninstallers.Count -ne 1) {
        throw "Expected one generated Inno Setup uninstaller, found $($uninstallers.Count)."
    }
    $uninstallerPath = $uninstallers[0].FullName

    $installedCount = 0
    foreach ($stagedFile in $stagedFiles) {
        $relativePath = [System.IO.Path]::GetRelativePath($stage, $stagedFile.FullName)
        $installedFile = Join-Path $installPath $relativePath
        if (-not (Test-Path -LiteralPath $installedFile -PathType Leaf)) {
            throw "Per-user install did not write staged payload file: $relativePath"
        }
        $installedCount++
    }

    [void] (Invoke-BoundedInstallerProcess -FilePath $uninstallerPath `
        -ArgumentList '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART' `
        -TimeoutSeconds $TimeoutSeconds -Description 'Per-user uninstaller')

    $remaining = @()
    $uninstallerRemaining = $true
    $removalDeadline = [DateTime]::UtcNow.AddSeconds(10)
    while ([DateTime]::UtcNow -lt $removalDeadline) {
        $remaining = @(
            foreach ($stagedFile in $stagedFiles) {
                $relativePath = [System.IO.Path]::GetRelativePath($stage, $stagedFile.FullName)
                $installedFile = Join-Path $installPath $relativePath
                if (Test-Path -LiteralPath $installedFile) {
                    $relativePath
                }
            }
        )
        $uninstallerRemaining = Test-Path -LiteralPath $uninstallerPath
        if ($remaining.Count -eq 0 -and -not $uninstallerRemaining) {
            break
        }
        Start-Sleep -Milliseconds 200
    }
    if ($remaining.Count -gt 0) {
        throw "Uninstall left staged payload files behind: $($remaining -join ', ')"
    }
    if (Test-Path -LiteralPath $application) {
        throw 'Uninstall left canexus-studio.exe behind.'
    }
    if ($uninstallerRemaining) {
        throw 'Uninstall left its generated uninstaller behind.'
    }

    Write-Output "Windows installer lifecycle passed: installed and removed $installedCount staged per-user payload files and the generated uninstaller."
}
finally {
    if (Test-Path -LiteralPath $testRoot) {
        Remove-Item -LiteralPath $testRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}
