param(
    [Parameter(Mandatory = $true, Position = 0)]
    [ValidateNotNullOrEmpty()]
    [string] $ExecutablePath,

    [Parameter()]
    [ValidateRange(1, 120)]
    [int] $TimeoutSeconds = 15
)

$ErrorActionPreference = 'Stop'

if (-not (Test-Path -LiteralPath $ExecutablePath -PathType Leaf)) {
    throw "Packaged application executable was not found: $ExecutablePath"
}

$fullExecutablePath = (Resolve-Path -LiteralPath $ExecutablePath).Path
if ([System.IO.Path]::GetExtension($fullExecutablePath) -ine '.exe') {
    throw "Expected a packaged Windows executable (.exe): $fullExecutablePath"
}

Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes

$application = $null

function Get-ApplicationWindow {
    param(
        [Parameter(Mandatory = $true)]
        [System.Diagnostics.Process] $Process
    )

    $Process.Refresh()
    if ($Process.HasExited) {
        throw "CANexus Studio exited before its window became available (exit code $($Process.ExitCode))."
    }
    if ($Process.MainWindowHandle -eq [IntPtr]::Zero) {
        return $null
    }

    try {
        return [System.Windows.Automation.AutomationElement]::FromHandle($Process.MainWindowHandle)
    }
    catch [System.Windows.Automation.ElementNotAvailableException] {
        return $null
    }
}

function Wait-ForApplicationWindow {
    param(
        [Parameter(Mandatory = $true)]
        [System.Diagnostics.Process] $Process,
        [Parameter(Mandatory = $true)]
        [int] $TimeoutSeconds
    )

    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    while ([DateTime]::UtcNow -lt $deadline) {
        $window = Get-ApplicationWindow -Process $Process
        if ($null -ne $window) {
            return $window
        }
        Start-Sleep -Milliseconds 100
    }

    throw "CANexus Studio did not create its window within $TimeoutSeconds seconds."
}

function Find-WindowElement {
    param(
        [Parameter(Mandatory = $true)]
        [System.Windows.Automation.AutomationElement] $Window,
        [Parameter(Mandatory = $true)]
        [string] $Name,
        [Parameter()]
        [System.Windows.Automation.ControlType] $ControlType
    )

    $nameCondition = [System.Windows.Automation.PropertyCondition]::new(
        [System.Windows.Automation.AutomationElement]::NameProperty,
        $Name
    )
    if ($PSBoundParameters.ContainsKey('ControlType')) {
        $typeCondition = [System.Windows.Automation.PropertyCondition]::new(
            [System.Windows.Automation.AutomationElement]::ControlTypeProperty,
            $ControlType
        )
        $conditions = [System.Windows.Automation.Condition[]] @($nameCondition, $typeCondition)
        $condition = [System.Windows.Automation.AndCondition]::new($conditions)
    }
    else {
        $condition = $nameCondition
    }

    return $Window.FindFirst(
        [System.Windows.Automation.TreeScope]::Descendants,
        $condition
    )
}

function Wait-ForWindowElement {
    param(
        [Parameter(Mandatory = $true)]
        [System.Windows.Automation.AutomationElement] $Window,
        [Parameter(Mandatory = $true)]
        [string] $Name,
        [Parameter()]
        [System.Windows.Automation.ControlType] $ControlType,
        [switch] $Absent,
        [Parameter(Mandatory = $true)]
        [int] $TimeoutSeconds
    )

    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    while ([DateTime]::UtcNow -lt $deadline) {
        if ($PSBoundParameters.ContainsKey('ControlType')) {
            $element = Find-WindowElement -Window $Window -Name $Name -ControlType $ControlType
        }
        else {
            $element = Find-WindowElement -Window $Window -Name $Name
        }
        if ($Absent -and $null -eq $element) {
            return
        }
        if (!$Absent -and $null -ne $element) {
            return $element
        }
        Start-Sleep -Milliseconds 100
    }

    $expected = if ($Absent) { 'to disappear from' } else { 'to appear in' }
    throw "Timed out after $TimeoutSeconds seconds waiting for '$Name' $expected the CANexus Studio window."
}

function Get-RawWindowDescendants {
    param(
        [Parameter(Mandatory = $true)]
        [System.Windows.Automation.AutomationElement] $Window
    )

    $walker = [System.Windows.Automation.TreeWalker]::RawViewWalker
    $pending = New-Object System.Collections.ArrayList
    $elements = New-Object System.Collections.ArrayList
    [void] $pending.Add($Window)

    while ($pending.Count -gt 0 -and $elements.Count -lt 1500) {
        $last = $pending.Count - 1
        $parent = $pending[$last]
        $pending.RemoveAt($last)

        try {
            $child = $walker.GetFirstChild($parent)
            while ($null -ne $child -and $elements.Count -lt 1500) {
                [void] $elements.Add($child)
                [void] $pending.Add($child)
                $child = $walker.GetNextSibling($child)
            }
        }
        catch [System.Windows.Automation.ElementNotAvailableException] {
            continue
        }
    }

    return $elements
}

function Find-CanIdInput {
    param(
        [Parameter(Mandatory = $true)]
        [System.Windows.Automation.AutomationElement] $Window
    )

    foreach ($element in (Get-RawWindowDescendants -Window $Window)) {
        try {
            $current = $element.Current
            if ($current.ControlType -ne [System.Windows.Automation.ControlType]::Edit) {
                continue
            }
            if ($current.Name -ceq 'CAN ID') {
                return $element
            }

            $label = $current.LabeledBy
            if ($null -ne $label -and $label.Current.Name -ceq 'CAN ID') {
                return $element
            }
        }
        catch [System.Windows.Automation.ElementNotAvailableException] {
            continue
        }
    }

    return $null
}

function Format-WindowAccessibilitySummary {
    param(
        [Parameter(Mandatory = $true)]
        [System.Windows.Automation.AutomationElement] $Window
    )

    $summary = New-Object System.Collections.Generic.List[string]
    foreach ($element in (Get-RawWindowDescendants -Window $Window)) {
        if ($summary.Count -ge 200) {
            break
        }
        try {
            $current = $element.Current
            $summary.Add(('{0} | {1}' -f $current.ControlType.ProgrammaticName, $current.Name))
        }
        catch [System.Windows.Automation.ElementNotAvailableException] {
            $summary.Add('<unavailable element>')
        }
    }

    if ($summary.Count -eq 0) {
        return '<no raw descendants exposed>'
    }
    return ($summary -join [Environment]::NewLine)
}

function Wait-ForCanIdInput {
    param(
        [Parameter(Mandatory = $true)]
        [System.Diagnostics.Process] $Process,
        [Parameter(Mandatory = $true)]
        [int] $TimeoutSeconds
    )

    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    $window = $null
    while ([DateTime]::UtcNow -lt $deadline) {
        # AccessKit can publish its UIA tree after the native HWND is available.
        # Reacquire the process window on each poll so a cached UIA proxy from
        # the first frame cannot hide the subsequently published descendants.
        $window = Get-ApplicationWindow -Process $Process
        if ($null -eq $window) {
            Start-Sleep -Milliseconds 100
            continue
        }

        $element = Find-CanIdInput -Window $window
        if ($null -ne $element) {
            return [pscustomobject]@{ Window = $window; Element = $element }
        }
        Start-Sleep -Milliseconds 100
    }

    # Refresh once more for diagnostics so the report describes the live,
    # process-owned window rather than an earlier cached UIA element.
    $window = Get-ApplicationWindow -Process $Process
    $summary = if ($null -eq $window) {
        '<application window unavailable at timeout>'
    }
    else {
        Format-WindowAccessibilitySummary -Window $window
    }
    throw "Timed out after $TimeoutSeconds seconds looking for an Edit named 'CAN ID' or an Edit whose exact LabeledBy name is 'CAN ID'. Raw descendants in the CANexus Studio window (ControlType | Name):`n$summary"
}

function Invoke-WindowElement {
    param(
        [Parameter(Mandatory = $true)]
        [System.Windows.Automation.AutomationElement] $Element,
        [Parameter(Mandatory = $true)]
        [string] $Name
    )

    $pattern = $null
    if ($Element.TryGetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern, [ref] $pattern)) {
        ([System.Windows.Automation.InvokePattern] $pattern).Invoke()
        return
    }
    if ($Element.TryGetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern, [ref] $pattern)) {
        ([System.Windows.Automation.SelectionItemPattern] $pattern).Select()
        return
    }
    if ($Element.TryGetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern, [ref] $pattern)) {
        $togglePattern = [System.Windows.Automation.TogglePattern] $pattern
        if ($togglePattern.Current.ToggleState -ne [System.Windows.Automation.ToggleState]::On) {
            $togglePattern.Toggle()
        }
        return
    }

    throw "The '$Name' control exposes no UI Automation Invoke, SelectionItem, or Toggle pattern."
}

try {
    $application = Start-Process -FilePath $fullExecutablePath -PassThru
    $window = Wait-ForApplicationWindow -Process $application -TimeoutSeconds $TimeoutSeconds

    $canIdResult = Wait-ForCanIdInput -Process $application -TimeoutSeconds $TimeoutSeconds
    $window = $canIdResult.Window
    $canId = $canIdResult.Element
    if (-not $canId.Current.IsEnabled) {
        throw "The CAN ID input is present but disabled."
    }

    foreach ($themeName in @('System theme', 'Dark theme', 'Light theme')) {
        [void] (Wait-ForWindowElement -Window $window -Name $themeName -TimeoutSeconds $TimeoutSeconds)
    }
    $darkTheme = Wait-ForWindowElement -Window $window -Name 'Dark theme' -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $darkTheme -Name 'Dark theme'

    $start = Wait-ForWindowElement -Window $window -Name 'Start' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) `
        -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $start -Name 'Start'
    [void] (Wait-ForWindowElement -Window $window -Name 'Capturing' -TimeoutSeconds $TimeoutSeconds)

    $fdRow = Wait-ForWindowElement -Window $window -Name '1' -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $fdRow -Name 'Sequence 1'
    $fdDetails = 'DLC 15 {0} 64 payload bytes' -f [char] 0x00b7
    [void] (Wait-ForWindowElement -Window $window -Name $fdDetails -TimeoutSeconds $TimeoutSeconds)

    $fixed = Wait-ForWindowElement -Window $window -Name 'Fixed' -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $fixed -Name 'Fixed'
    [void] (Wait-ForWindowElement -Window $window -Name 'Cycle (ms)' -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForWindowElement -Window $window -Name $fdDetails -TimeoutSeconds $TimeoutSeconds)

    $chronological = Wait-ForWindowElement -Window $window -Name 'Chronological' -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $chronological -Name 'Chronological'
    Wait-ForWindowElement -Window $window -Name 'Cycle (ms)' -Absent -TimeoutSeconds $TimeoutSeconds

    $stop = Wait-ForWindowElement -Window $window -Name 'Stop' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) `
        -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $stop -Name 'Stop'
    [void] (Wait-ForWindowElement -Window $window -Name 'Stopped' -TimeoutSeconds $TimeoutSeconds)

    Write-Output 'Windows UI Automation passed: CAN ID, theme labels, virtual capture, FD Inspector, both Trace views, and Stop.'
}
finally {
    if ($null -ne $application) {
        $application.Refresh()
        if (-not $application.HasExited) {
            Stop-Process -Id $application.Id -Force -ErrorAction SilentlyContinue
            [void] $application.WaitForExit(5000)
        }
        $application.Dispose()
    }
}
