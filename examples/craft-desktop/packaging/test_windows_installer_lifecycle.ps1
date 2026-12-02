param(
    [Parameter(Mandatory = $true)]
    [string] $InstallPath,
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

if (-not [System.IO.Path]::IsPathRooted($InstallPath)) {
    throw "Install path must be absolute: $InstallPath"
}
$installPath = [System.IO.Path]::GetFullPath($InstallPath)
$stage = (Resolve-Path -LiteralPath $StagePath).Path
if (-not (Test-Path -LiteralPath $stage -PathType Container)) {
    throw "Windows staging directory does not exist: $stage"
}
if ([string]::IsNullOrWhiteSpace($env:RUNNER_TEMP) -or
    -not (Test-Path -LiteralPath $env:RUNNER_TEMP -PathType Container)) {
    throw 'RUNNER_TEMP must name an existing per-job temporary directory.'
}

$runnerTemp = [System.IO.Path]::GetFullPath($env:RUNNER_TEMP)
if (-not $installPath.StartsWith($runnerTemp.TrimEnd([System.IO.Path]::DirectorySeparatorChar) + [System.IO.Path]::DirectorySeparatorChar, [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "Install path must be a unique destination inside RUNNER_TEMP: $installPath"
}
if ([System.IO.Path]::GetFileName($installPath) -notmatch '^CANexus Studio test [0-9a-f]{32}$') {
    throw "Install path must use the unique per-job CANexus destination: $installPath"
}
if (-not (Test-Path -LiteralPath $installPath -PathType Container)) {
    throw "Previously installed application directory does not exist: $installPath"
}
$stagedFiles = @(Get-ChildItem -LiteralPath $stage -File -Recurse)
if ($stagedFiles.Count -eq 0) {
    throw "Windows staging directory contains no files: $stage"
}

$application = Join-Path $installPath 'canexus-studio.exe'
if (-not (Test-Path -LiteralPath $application -PathType Leaf)) {
   throw 'Previously installed app does not contain canexus-studio.exe.'
}
$uninstallers = @(Get-ChildItem -LiteralPath $installPath -Filter 'unins*.exe' -File)
if ($uninstallers.Count -ne 1) {
   throw "Expected one generated Inno Setup uninstaller in the tested install, found $($uninstallers.Count)."
}
$uninstallerPath = $uninstallers[0].FullName
$uninstallerDataPath = [System.IO.Path]::ChangeExtension($uninstallerPath, '.dat')
if (-not (Test-Path -LiteralPath $uninstallerDataPath -PathType Leaf)) {
   throw 'Generated Inno Setup uninstaller data file was not found.'
}

$installedCount = 0
foreach ($stagedFile in $stagedFiles) {
   $relativePath = [System.IO.Path]::GetRelativePath($stage, $stagedFile.FullName)
   $installedFile = Join-Path $installPath $relativePath
   if (-not (Test-Path -LiteralPath $installedFile -PathType Leaf)) {
       throw "Previously installed app is missing staged payload file: $relativePath"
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
   $uninstallerDataRemaining = Test-Path -LiteralPath $uninstallerDataPath
   if ($remaining.Count -eq 0 -and -not $uninstallerRemaining -and -not $uninstallerDataRemaining) {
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
if ($uninstallerDataRemaining) {
   throw 'Uninstall left its generated uninstaller data file behind.'
}

Write-Output "Windows installer lifecycle passed: uninstalled the same per-user copy exercised by UI Automation, removing $installedCount staged payload files and the generated uninstaller pair. Inno Setup may leave temporary child directories; this check does not claim a pristine Windows environment."
