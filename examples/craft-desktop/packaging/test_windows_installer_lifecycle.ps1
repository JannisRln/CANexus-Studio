[CmdletBinding(DefaultParameterSetName = 'ExistingInstall')]
param(
    [Parameter(Mandatory = $true, ParameterSetName = 'ExistingInstall')]
    [string] $InstallPath,
    [Parameter(Mandatory = $true, ParameterSetName = 'ExistingInstall')]
    [string] $StagePath,
    [Parameter(Mandatory = $true, ParameterSetName = 'Artifact')]
    [string] $InstallerPath,
    [Parameter(Mandatory = $true, ParameterSetName = 'Artifact')]
    [string] $PayloadReportPath,
    [ValidateRange(1, 120)]
    [int] $TimeoutSeconds = 30
)

$ErrorActionPreference = 'Stop'
$artifactMode = $PSCmdlet.ParameterSetName -eq 'Artifact'

function Get-SafeRelativePath {
    param([string] $RelativePath, [string] $Root)

    if ([string]::IsNullOrWhiteSpace($RelativePath) -or
        [System.IO.Path]::IsPathRooted($RelativePath) -or
        $RelativePath.Contains('\') -or $RelativePath.Contains(':')) {
        throw "Payload report contains an unsafe relative path: $RelativePath"
    }
    $segments = $RelativePath.Split('/')
    foreach ($segment in $segments) {
        if ([string]::IsNullOrWhiteSpace($segment) -or $segment -eq '.' -or $segment -eq '..') {
            throw "Payload report contains an unsafe relative path: $RelativePath"
        }
    }
    $rootPath = [System.IO.Path]::GetFullPath($Root)
    $candidate = [System.IO.Path]::GetFullPath((Join-Path $rootPath ($RelativePath.Replace('/', '\'))))
    $rootPrefix = $rootPath.TrimEnd([System.IO.Path]::DirectorySeparatorChar) + [System.IO.Path]::DirectorySeparatorChar
    if (-not $candidate.StartsWith($rootPrefix, [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "Payload report path escaped its install directory: $RelativePath"
    }
    return $candidate
}

function Invoke-BoundedInstallerProcess {
    param(
        [Parameter(Mandatory = $true)]
        [string] $FilePath,
        [string] $ArgumentList,
        [Parameter(Mandatory = $true)]
        [int] $TimeoutSeconds,
        [Parameter(Mandatory = $true)]
        [string] $Description,
        [switch] $ShowWindow
    )

    $startParameters = @{ FilePath = $FilePath; ArgumentList = $ArgumentList; PassThru = $true }
    if (-not $ShowWindow) {
        $startParameters.WindowStyle = 'Hidden'
    }

    $process = Start-Process @startParameters
    try {
        if (-not $process.WaitForExit($TimeoutSeconds * 1000)) {
            try { $process.Kill() }
            catch [System.InvalidOperationException] { }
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

function Test-ExistingAppRegistration {
    $key = 'CANexusStudio.VirtualDesktop_is1'
    foreach ($path in @(
        "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$key",
        "HKCU:\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\$key"
    )) {
        if (Test-Path -LiteralPath $path) { return $true }
    }
    return $false
}

$ownedRoot = $null
$installedCount = 0
$uninstallerPath = $null
$uninstallerDataPath = $null
$artifactInstallAttempted = $false
$ownedRootCreated = $false
$safeToRemoveRoot = $true

try {
    if ($artifactMode) {
        $installer = (Resolve-Path -LiteralPath $InstallerPath).Path
        $reportFile = (Resolve-Path -LiteralPath $PayloadReportPath).Path
        if ([System.IO.Path]::GetExtension($installer) -ine '.exe' -or
            [System.IO.Path]::GetFileName($installer) -notlike 'CANexus-Studio-*-windows-x64-setup.exe') {
            throw "Expected a CANexus Studio Windows x64 setup artifact: $installer"
        }
        if ([System.IO.Path]::GetFileName($reportFile) -ine 'installed-payload.json') {
            throw "Expected the same-run installed-payload.json report: $reportFile"
        }
        if (Test-ExistingAppRegistration) {
            throw 'A CANexus Studio per-user uninstall registration already exists. Use a clean Windows user profile to avoid changing an existing installation.'
        }

        $report = Get-Content -LiteralPath $reportFile -Raw | ConvertFrom-Json
        if ($null -eq $report.PSObject.Properties['ok'] -or
            $null -eq $report.PSObject.Properties['verified_file_count'] -or
            $null -eq $report.PSObject.Properties['verified_files'] -or
            $null -eq $report.PSObject.Properties['extras'] -or
            $null -eq $report.PSObject.Properties['errors']) {
            throw 'Payload report does not match the installed-payload.json schema.'
        }
        if ($report.ok -ne $true -or $report.errors) {
            throw 'Payload report must have ok=true and no errors.'
        }

        $payloadFiles = @($report.verified_files)
        $reportedExtras = @($report.extras)
        if ($payloadFiles.Count -eq 0 -or [long] $report.verified_file_count -ne $payloadFiles.Count) {
            throw 'Payload report verified_file_count does not match verified_files.'
        }
        $seenPaths = @{}
        foreach ($entry in $payloadFiles) {
            $relative = [string] $entry.path
            [void] (Get-SafeRelativePath -RelativePath $relative -Root ([System.IO.Path]::GetTempPath()))
            if ($null -eq $entry.size -or [long] $entry.size -lt 0 -or
                [string] $entry.sha256 -notmatch '^[0-9a-fA-F]{64}$') {
                throw "Invalid size or SHA-256 for payload path: $relative"
            }
            $key = $relative.Replace('/', '\')
            if ($seenPaths.ContainsKey($key)) { throw "Duplicate payload path: $relative" }
            $seenPaths[$key] = $true
        }
        if (-not $seenPaths.ContainsKey('canexus-studio.exe')) {
            throw 'Payload report does not include canexus-studio.exe.'
        }

        $extraPaths = @()
        foreach ($entry in $reportedExtras) {
            $relative = [string] $entry.path
            [void] (Get-SafeRelativePath -RelativePath $relative -Root ([System.IO.Path]::GetTempPath()))
            $key = $relative.Replace('/', '\')
            if ($seenPaths.ContainsKey($key)) {
                throw "Duplicate path in payload report: $relative"
            }
            $seenPaths[$key] = $true
            $extraPaths += $relative
        }
        $reportedUninstallers = @($reportedExtras | Where-Object { [string] $_.path -match '^unins[0-9]+\.exe$' })
        $reportedUninstallerData = @($reportedExtras | Where-Object { [string] $_.path -match '^unins[0-9]+\.dat$' })
        if ($reportedExtras.Count -ne 2 -or $reportedUninstallers.Count -ne 1 -or $reportedUninstallerData.Count -ne 1 -or
            [System.IO.Path]::ChangeExtension([string] $reportedUninstallers[0].path, '.dat') -ine [string] $reportedUninstallerData[0].path) {
            throw 'Payload report extras must identify one matching uninsNNN.exe/.dat pair.'
        }
        $expectedUninstallerName = [string] $reportedUninstallers[0].path
        $expectedUninstallerDataName = [string] $reportedUninstallerData[0].path

        $tempRoot = [System.IO.Path]::GetFullPath([System.IO.Path]::GetTempPath())
        if (-not (Test-Path -LiteralPath $tempRoot -PathType Container)) {
            throw "Windows temporary directory does not exist: $tempRoot"
        }
        $ownedRoot = Join-Path $tempRoot ("CANexus installer artifact verification " + [guid]::NewGuid().ToString('N'))
        $installPath = Join-Path $ownedRoot 'install'
        if (Test-Path -LiteralPath $ownedRoot) { throw "Unique test directory already exists: $ownedRoot" }
        New-Item -ItemType Directory -Path $ownedRoot | Out-Null
        $ownedRootCreated = $true
        New-Item -ItemType Directory -Path $installPath | Out-Null
        Write-Output "Installer SHA-256: $((Get-FileHash -LiteralPath $installer -Algorithm SHA256).Hash.ToLowerInvariant())"
        Write-Output "Same-run payload report SHA-256: $((Get-FileHash -LiteralPath $reportFile -Algorithm SHA256).Hash.ToLowerInvariant())"
        Write-Output "Owned per-user temporary install: $installPath"

        $artifactInstallAttempted = $true
        $installArguments = "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /DIR=`"$installPath`""
        [void] (Invoke-BoundedInstallerProcess -FilePath $installer -ArgumentList $installArguments `
            -TimeoutSeconds $TimeoutSeconds -Description 'Windows installer')
    }
    else {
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
        $runnerPrefix = $runnerTemp.TrimEnd([System.IO.Path]::DirectorySeparatorChar) + [System.IO.Path]::DirectorySeparatorChar
        if (-not $installPath.StartsWith($runnerPrefix, [System.StringComparison]::OrdinalIgnoreCase)) {
            throw "Install path must be inside RUNNER_TEMP: $installPath"
        }
        if ([System.IO.Path]::GetFileName($installPath) -notmatch '^CANexus Studio test [0-9a-f]{32}$') {
            throw "Install path must use the unique per-job CANexus destination: $installPath"
        }
        if (-not (Test-Path -LiteralPath $installPath -PathType Container)) {
            throw "Previously installed application directory does not exist: $installPath"
        }
        $payloadFiles = @(Get-ChildItem -LiteralPath $stage -File -Recurse)
        if ($payloadFiles.Count -eq 0) { throw "Windows staging directory contains no files: $stage" }
    }

    $application = Join-Path $installPath 'canexus-studio.exe'
    if (-not (Test-Path -LiteralPath $application -PathType Leaf)) {
        throw 'Install did not create canexus-studio.exe.'
    }
    $uninstallers = @(Get-ChildItem -LiteralPath $installPath -Filter 'unins*.exe' -File)
    if ($uninstallers.Count -ne 1) {
        throw "Expected one generated Inno Setup uninstaller, found $($uninstallers.Count)."
    }
    $uninstallerPath = $uninstallers[0].FullName
    $uninstallerDataPath = [System.IO.Path]::ChangeExtension($uninstallerPath, '.dat')
    if (-not (Test-Path -LiteralPath $uninstallerDataPath -PathType Leaf)) {
        throw 'Generated Inno Setup uninstaller data file was not found.'
    }
    if ($artifactMode -and ($uninstallers[0].Name -ine $expectedUninstallerName -or
        [System.IO.Path]::GetFileName($uninstallerDataPath) -ine $expectedUninstallerDataName)) {
        throw 'Installed Inno Setup uninstaller pair does not match the same-run payload report names.'
    }
    if ($artifactMode) {
        foreach ($relative in $extraPaths) {
            if (-not (Test-Path -LiteralPath (Get-SafeRelativePath -RelativePath $relative -Root $installPath) -PathType Leaf)) {
                throw "Installer-added file from the payload report is missing: $relative"
            }
        }
    }

    if ($artifactMode) {
        foreach ($entry in $payloadFiles) {
            $relative = [string] $entry.path
            $installedFile = Get-SafeRelativePath -RelativePath $relative -Root $installPath
            if (-not (Test-Path -LiteralPath $installedFile -PathType Leaf)) {
                throw "Installed payload file is missing: $relative"
            }
            $file = Get-Item -LiteralPath $installedFile
            if (($file.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
                throw "Installed payload path is a reparse point: $relative"
            }
            if ([long] $file.Length -ne [long] $entry.size) {
                throw "Installed payload size differs from the same-run report: $relative"
            }
            $actualHash = (Get-FileHash -LiteralPath $installedFile -Algorithm SHA256).Hash
            if ($actualHash -ine [string] $entry.sha256) {
                throw "Installed payload SHA-256 differs from the same-run report: $relative"
            }
            $installedCount++
        }
        Write-Output "Installed payload verified: $($payloadFiles.Count) files match size and SHA-256; $($extraPaths.Count) installer-added paths match the report."

        [void] (Invoke-BoundedInstallerProcess -FilePath $application -ArgumentList '--smoke' `
            -TimeoutSeconds $TimeoutSeconds -Description 'Installed application --smoke' -ShowWindow)
        Write-Output 'Installed application --smoke passed.'
    }
    else {
        foreach ($stagedFile in $payloadFiles) {
            $relative = $stagedFile.FullName.Substring($stage.Length).TrimStart('\', '/')
            $installedFile = Join-Path $installPath $relative
            if (-not (Test-Path -LiteralPath $installedFile -PathType Leaf)) {
                throw "Per-user install did not write staged payload file: $relative"
            }
            $installedCount++
        }
    }

    [void] (Invoke-BoundedInstallerProcess -FilePath $uninstallerPath `
        -ArgumentList '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART' `
        -TimeoutSeconds $TimeoutSeconds -Description 'Per-user uninstaller')

    $pathsToRemove = if ($artifactMode) {
        @($payloadFiles | ForEach-Object { [string] $_.path }) + @($reportedExtras | ForEach-Object { [string] $_.path })
    }
    else {
        @($payloadFiles | ForEach-Object { $_.FullName.Substring($stage.Length).TrimStart('\', '/') })
    }
    $remaining = @()
    $uninstallerRemaining = $true
    $uninstallerDataRemaining = $true
    $removalDeadline = [DateTime]::UtcNow.AddSeconds(15)
    while ([DateTime]::UtcNow -lt $removalDeadline) {
        $remaining = @(
            foreach ($relative in $pathsToRemove) {
                $installedFile = if ($artifactMode) {
                    Get-SafeRelativePath -RelativePath $relative -Root $installPath
                }
                else { Join-Path $installPath $relative }
                if (Test-Path -LiteralPath $installedFile) { $relative }
            }
        )
        $uninstallerRemaining = Test-Path -LiteralPath $uninstallerPath
        $uninstallerDataRemaining = Test-Path -LiteralPath $uninstallerDataPath
        if ($remaining.Count -eq 0 -and -not $uninstallerRemaining -and -not $uninstallerDataRemaining) { break }
        Start-Sleep -Milliseconds 200
    }
    if ($remaining.Count -gt 0) { throw "Uninstall left files behind: $($remaining -join ', ')" }
    if (Test-Path -LiteralPath $application) { throw 'Uninstall left canexus-studio.exe behind.' }
    if ($uninstallerRemaining) { throw 'Uninstall left its generated uninstaller behind.' }
    if ($uninstallerDataRemaining) { throw 'Uninstall left its generated uninstaller data file behind.' }
    if ($artifactMode -and (Test-ExistingAppRegistration)) {
        throw 'Uninstall left the CANexus Studio per-user registration behind.'
    }

    if ($artifactMode) {
        Write-Output "Windows artifact lifecycle passed: installed, smoke-tested, and removed $($payloadFiles.Count) reported payload files and the uninstaller pair."
    }
    else {
        Write-Output "Windows installer lifecycle passed: installed and removed $installedCount staged per-user payload files and the generated uninstaller."
    }
}
finally {
    if ($artifactMode -and $ownedRootCreated -and $ownedRoot -and (Test-Path -LiteralPath $ownedRoot -PathType Container)) {
        if ($artifactInstallAttempted) {
            $cleanupUninstallers = @(Get-ChildItem -LiteralPath $installPath -Filter 'unins*.exe' -File -ErrorAction SilentlyContinue)
            if ($cleanupUninstallers.Count -eq 1) {
                try {
                    [void] (Invoke-BoundedInstallerProcess -FilePath $cleanupUninstallers[0].FullName `
                        -ArgumentList '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART' `
                        -TimeoutSeconds $TimeoutSeconds -Description 'Failure cleanup uninstaller')
                }
                catch {
                    $safeToRemoveRoot = $false
                    Write-Warning "Failure cleanup could not complete uninstall; preserving $ownedRoot. $($_.Exception.Message)"
                }
            }
            elseif ($cleanupUninstallers.Count -gt 1) {
                $safeToRemoveRoot = $false
                Write-Warning "Multiple uninstaller executables found; preserving $ownedRoot"
            }
            if (Test-ExistingAppRegistration) {
                $safeToRemoveRoot = $false
                Write-Warning "The uninstall registration remains; preserving recovery directory $ownedRoot"
            }
        }
        if ($safeToRemoveRoot) {
            Remove-Item -LiteralPath $ownedRoot -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}
