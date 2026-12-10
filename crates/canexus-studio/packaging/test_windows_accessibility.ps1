param(
    [Parameter(Mandatory = $true, Position = 0)]
    [ValidateNotNullOrEmpty()]
    [string] $ExecutablePath,

    [Parameter()]
    [ValidateRange(1, 120)]
    [int] $TimeoutSeconds = 15,

    [Parameter()]
    [switch] $KeyboardOnly,

    [Parameter()]
    [switch] $CommandPaletteOnly,

    [Parameter()]
    [switch] $ClipboardOnly,

    [Parameter()]
    [switch] $FloatingPanelsOnly,

    [Parameter()]
    [switch] $Showcase
)

$ErrorActionPreference = 'Stop'

if (-not (Test-Path -LiteralPath $ExecutablePath -PathType Leaf)) {
    throw "Packaged application executable was not found: $ExecutablePath"
}

$fullExecutablePath = (Resolve-Path -LiteralPath $ExecutablePath).Path
if ([System.IO.Path]::GetExtension($fullExecutablePath) -ine '.exe') {
    throw "Expected a packaged Windows executable (.exe): $fullExecutablePath"
}
if ($KeyboardOnly -and $CommandPaletteOnly) {
    throw 'The -KeyboardOnly and -CommandPaletteOnly phases cannot run together.'
}
if ($ClipboardOnly -and ($KeyboardOnly -or $CommandPaletteOnly)) {
    throw 'The -ClipboardOnly phase cannot run with another keyboard-only phase.'
}
if ($FloatingPanelsOnly -and ($KeyboardOnly -or $CommandPaletteOnly -or $ClipboardOnly -or $Showcase)) {
    throw 'The -FloatingPanelsOnly phase cannot run with another acceptance phase.'
}
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
Add-Type -AssemblyName WindowsBase

$application = $null
$clipboardStateDirectory = $null
$floatingStateDirectory = $null
$originalLocalAppData = $null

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

function Wait-ForApplicationElement {
    param(
        [System.Diagnostics.Process] $Process,
        [string] $Name,
        [System.Windows.Automation.ControlType] $ControlType,
        [int] $TimeoutSeconds
    )

    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    while ([DateTime]::UtcNow -lt $deadline) {
        $window = Get-ApplicationWindow -Process $Process
        if ($null -ne $window) {
            if ($PSBoundParameters.ContainsKey('ControlType')) {
                $element = Find-WindowElement -Window $window -Name $Name -ControlType $ControlType
            }
            else {
                $element = Find-WindowElement -Window $window -Name $Name
            }
            if ($null -ne $element) {
                return $element
            }
        }
        Start-Sleep -Milliseconds 100
    }
    throw "Timed out after $TimeoutSeconds seconds waiting for '$Name' in CANexus Studio."
}

function Disable-TraceFollow {
    param(
        [System.Diagnostics.Process] $Process,
        [int] $TimeoutSeconds
    )

    $follow = Wait-ForApplicationElement -Process $Process -Name 'Follow' `
        -ControlType ([System.Windows.Automation.ControlType]::CheckBox) -TimeoutSeconds $TimeoutSeconds
    if ($follow.Current.ProcessId -ne $Process.Id -or -not $follow.Current.IsEnabled) {
        throw "The chronological Follow control is disabled or not owned by CANexus Studio PID $($Process.Id)."
    }
    $pattern = $null
    if (-not $follow.TryGetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern, [ref] $pattern)) {
        throw 'The chronological Follow control does not expose a UI Automation Toggle pattern.'
    }
    $pattern = [System.Windows.Automation.TogglePattern] $pattern
    if ($pattern.Current.ToggleState -eq [System.Windows.Automation.ToggleState]::On) {
        $pattern.Toggle()
    }
    elseif ($pattern.Current.ToggleState -ne [System.Windows.Automation.ToggleState]::Off) {
        throw 'The chronological Follow control has an unsupported UI Automation toggle state.'
    }

    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    while ([DateTime]::UtcNow -lt $deadline) {
        $window = Get-ApplicationWindow -Process $Process
        if ($null -ne $window) {
            $follow = Find-WindowElement -Window $window -Name 'Follow' `
                -ControlType ([System.Windows.Automation.ControlType]::CheckBox)
            if ($null -ne $follow -and $follow.Current.ProcessId -eq $Process.Id) {
                $pattern = $null
                if ($follow.TryGetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern, [ref] $pattern) -and
                    ([System.Windows.Automation.TogglePattern] $pattern).Current.ToggleState -eq [System.Windows.Automation.ToggleState]::Off) {
                    Write-Host 'Windows UIA: verified chronological Follow is Off before capture.'
                    return
                }
            }
        }
        Start-Sleep -Milliseconds 50
    }
    throw "Chronological Follow did not become Off within $TimeoutSeconds seconds."
}

function Wait-ForShowcaseControls {
    param(
        [System.Diagnostics.Process] $Process,
        [int] $TimeoutSeconds
    )

    $thresholdName = 'Alarm threshold (mV, 0' + [char] 0x2013 + '5000)'
    $expectedControls = @(
        [pscustomobject]@{
            Name = 'Synthetic state'
            ControlType = [System.Windows.Automation.ControlType]::ComboBox
        },
        [pscustomobject]@{
            Name = $thresholdName
            ControlType = [System.Windows.Automation.ControlType]::Edit
        }
    )
    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    $lastObserved = @()

    while ([DateTime]::UtcNow -lt $deadline) {
        $window = Get-ApplicationWindow -Process $Process
        if ($null -eq $window) {
            Start-Sleep -Milliseconds 100
            continue
        }
        if ($window.Current.ProcessId -ne $Process.Id) {
            throw "Showcase window PID $($window.Current.ProcessId) does not match launched process PID $($Process.Id)."
        }

        $elements = @(Get-RawWindowDescendants -Window $window)
        $lastObserved = @(
            foreach ($element in $elements) {
                try {
                    $current = $element.Current
                    $accessibleName = Get-AccessibleElementName -Element $element
                    if ($current.ProcessId -eq $Process.Id -and
                        ($current.ControlType -eq [System.Windows.Automation.ControlType]::ComboBox -or
                         $current.ControlType -eq [System.Windows.Automation.ControlType]::Edit -or
                         $accessibleName -ceq 'Synthetic state' -or
                         $accessibleName -ceq $thresholdName)) {
                        '{0} | {1} | PID {2} | offscreen={3}' -f `
                            $current.ControlType.ProgrammaticName, $accessibleName, $current.ProcessId, $current.IsOffscreen
                    }
                }
                catch [System.Windows.Automation.ElementNotAvailableException] {
                }
            }
        )

        $verified = [System.Collections.Generic.List[string]]::new()
        $allVerified = $true
        foreach ($expected in $expectedControls) {
            $matches = @(
                foreach ($element in $elements) {
                    try {
                        $current = $element.Current
                        if ($current.ProcessId -eq $Process.Id -and
                            $current.ControlType -eq $expected.ControlType -and
                            (Get-AccessibleElementName -Element $element) -ceq $expected.Name) {
                            $element
                        }
                    }
                    catch [System.Windows.Automation.ElementNotAvailableException] {
                    }
                }
            )
            if ($matches.Count -ne 1) {
                $allVerified = $false
                continue
            }

            $current = $matches[0].Current
            $bounds = $current.BoundingRectangle
            $isVisible = -not $current.IsOffscreen -and $bounds.Width -gt 0 -and $bounds.Height -gt 0
            if (-not $current.IsEnabled -or -not $isVisible) {
                $allVerified = $false
                continue
            }
            $verified.Add(('{0} | {1} | PID {2} | enabled | visible {3}x{4}' -f `
                $current.ControlType.ProgrammaticName, $current.Name, $current.ProcessId, $bounds.Width, $bounds.Height))
        }

        if ($allVerified -and $verified.Count -eq $expectedControls.Count) {
            return $verified.ToArray()
        }
        Start-Sleep -Milliseconds 100
    }

    $observed = if ($lastObserved.Count -eq 0) { '<no relevant controls in the launched process window>' } else { $lastObserved -join '; ' }
    throw "Timed out after $TimeoutSeconds seconds verifying process-bound showcase controls for PID $($Process.Id). Observed: $observed"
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

function Initialize-TopLevelWindowEnumeration {
    if ('CanexusTopLevelWindows' -as [type]) {
        return
    }

    Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
public static class CanexusTopLevelWindows {
    private delegate bool EnumWindowsProc(IntPtr window, IntPtr state);
    [DllImport("user32.dll")] [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool EnumWindows(EnumWindowsProc callback, IntPtr state);
    [DllImport("user32.dll")] [return: MarshalAs(UnmanagedType.Bool)]
    public static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")] [return: MarshalAs(UnmanagedType.Bool)]
    public static extern bool IsWindow(IntPtr window);
    [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr window, out uint processId);

    public static IntPtr[] VisibleForProcess(uint expectedProcessId) {
        var windows = new List<IntPtr>();
        EnumWindowsProc callback = delegate(IntPtr window, IntPtr state) {
            uint processId;
            GetWindowThreadProcessId(window, out processId);
            if (processId == expectedProcessId && IsWindowVisible(window)) windows.Add(window);
            return true;
        };
        EnumWindows(callback, IntPtr.Zero);
        GC.KeepAlive(callback);
        return windows.ToArray();
    }
}
'@
}

function Wait-ForInspectorFloatingWindow {
    param(
        [System.Diagnostics.Process] $Process,
        [IntPtr] $MainWindowHandle,
        [IntPtr[]] $BaselineHandles,
        [int] $TimeoutSeconds
    )

    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    $newWindows = @()
    while ([DateTime]::UtcNow -lt $deadline) {
        $Process.Refresh()
        if ($Process.HasExited) { throw 'CANexus Studio exited while opening the floating Inspector.' }
        $newWindows = @(
            [CanexusTopLevelWindows]::VisibleForProcess([uint32] $Process.Id) |
                Where-Object { $_ -ne $MainWindowHandle -and $_ -notin $BaselineHandles }
        )
        if ($newWindows.Count -eq 1) { return $newWindows[0] }
        Start-Sleep -Milliseconds 100
    }
    throw "Expected one new visible Inspector window owned by PID $($Process.Id); found $($newWindows -join ', ')."

}

function Wait-ForTopLevelWindowClosed {
    param(
        [System.Diagnostics.Process] $Process,
        [IntPtr] $Handle,
        [int] $TimeoutSeconds
    )

    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    while ([DateTime]::UtcNow -lt $deadline) {
        $Process.Refresh()
        if ($Process.HasExited) {
            throw "CANexus Studio exited while waiting for floating Inspector window 0x$('{0:X}' -f $Handle.ToInt64()) to close."
        }
        if (-not [CanexusTopLevelWindows]::IsWindow($Handle)) {
            return
        }
        Start-Sleep -Milliseconds 100
    }
    throw "Floating Inspector window 0x$('{0:X}' -f $Handle.ToInt64()) remained visible after docking."
}

function Find-VisibleInspectorTab {
    param(
        [System.Diagnostics.Process] $Process,
        [System.Windows.Automation.AutomationElement] $Window
    )

    foreach ($element in (Get-RawWindowDescendants -Window $Window)) {
        try {
            $current = $element.Current
            $bounds = $current.BoundingRectangle
            if ($current.ProcessId -eq $Process.Id -and $current.Name -ceq 'Inspector' -and
                -not $current.IsOffscreen -and $bounds.Width -gt 0 -and $bounds.Height -gt 0 -and
                ($current.ControlType -eq [System.Windows.Automation.ControlType]::TabItem -or
                 $current.ControlType -eq [System.Windows.Automation.ControlType]::Button)) {
                return $element
            }
        }
        catch [System.Windows.Automation.ElementNotAvailableException] {
            continue
        }
    }
    return $null
}

# The Process.MainWindowHandle can change when a child viewport is opened.
# Guard every native key against the original root HWND, not that heuristic.
function Send-RootDockingKey {
    param(
        [System.Diagnostics.Process] $Process,
        [IntPtr] $RootHandle,
        [string] $Keys
    )

    $Process.Refresh()
    if ($Process.HasExited -or [CanexusClipboardNative]::GetForegroundWindow() -ne $RootHandle) {
        throw 'Refusing docking input: the original CANexus root window is not foreground.'
    }
    $root = [System.Windows.Automation.AutomationElement]::FromHandle($RootHandle)
    if ($root.Current.ProcessId -ne $Process.Id -or $null -eq (Get-OwnedFocusedElement -Process $Process)) {
        throw 'Refusing docking input: the original root window or keyboard focus is not owned by CANexus.'
    }
    [System.Windows.Forms.SendKeys]::SendWait($Keys)
}

function Invoke-RootDockingCommand {
    param(
        [System.Diagnostics.Process] $Process,
        [IntPtr] $RootHandle,
        [string] $Name,
        [int] $TimeoutSeconds
    )

    if ([CanexusClipboardNative]::GetForegroundWindow() -ne $RootHandle -and
        -not [CanexusClipboardNative]::SetForegroundWindow($RootHandle)) {
        throw 'Windows refused to foreground the original CANexus root window.'
    }
    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    while ([CanexusClipboardNative]::GetForegroundWindow() -ne $RootHandle -and
        [DateTime]::UtcNow -lt $deadline) {
        Start-Sleep -Milliseconds 50
    }
    [void] (Wait-ForFocusedElement -Process $Process -TimeoutSeconds $TimeoutSeconds)
    Send-RootDockingKey -Process $Process -RootHandle $RootHandle -Keys '^{k}'
    [void] (Wait-ForFocusedNamedElement -Process $Process -ExpectedValue 'Type a command' -Property HelpText `
        -ControlType ([System.Windows.Automation.ControlType]::Edit) -TimeoutSeconds $TimeoutSeconds)
    Send-RootDockingKey -Process $Process -RootHandle $RootHandle -Keys $Name
    $root = [System.Windows.Automation.AutomationElement]::FromHandle($RootHandle)
    $command = Wait-ForWindowElement -Window $root -Name $Name `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    if (-not $command.Current.IsEnabled -or $command.Current.ProcessId -ne $Process.Id) {
        throw "Docking command '$Name' is unavailable or not owned by the application."
    }
    Send-RootDockingKey -Process $Process -RootHandle $RootHandle -Keys '{ENTER}'
}

function Invoke-FloatingPanelsOnlyAcceptance {
    param(
        [System.Diagnostics.Process] $Process,
        [int] $TimeoutSeconds
    )

    Initialize-ClipboardNativeInput
    Initialize-TopLevelWindowEnumeration
    Bring-ClipboardWindowToForeground -Process $Process
    $mainHandle = $Process.MainWindowHandle
    $mainWindow = Get-ApplicationWindow -Process $Process
    if ($null -eq $mainWindow -or $mainWindow.Current.ProcessId -ne $Process.Id) {
        throw "Main CANexus window is not owned by PID $($Process.Id)."
    }

    $inspector = $null
    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    while ([DateTime]::UtcNow -lt $deadline -and $null -eq $inspector) {
        $inspector = Find-VisibleInspectorTab -Process $Process -Window $mainWindow
        if ($null -eq $inspector) { Start-Sleep -Milliseconds 100 }
    }
    if ($null -eq $inspector) {
        throw 'No visible Inspector tab was found in the default CANexus workspace.'
    }

    Write-Host 'Windows floating-panel acceptance: opening Inspector tab context menu with owned native right-click.'
    $baselineHandles = [CanexusTopLevelWindows]::VisibleForProcess([uint32] $Process.Id)
    Send-TargetRightClick -Process $Process -Element $inspector
    $mainWindow = Get-ApplicationWindow -Process $Process
    $float = Wait-ForWindowElement -Window $mainWindow -Name 'Float Panel' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    if ($float.Current.ProcessId -ne $Process.Id -or -not $float.Current.IsEnabled) {
        throw 'Float Panel menu action is disabled or not owned by the CANexus process.'
    }
    Invoke-WindowElement -Element $float -Name 'Float Panel'

    $floating = Wait-ForInspectorFloatingWindow -Process $Process `
        -MainWindowHandle $mainHandle -BaselineHandles $baselineHandles -TimeoutSeconds $TimeoutSeconds
    $mainWindow = [System.Windows.Automation.AutomationElement]::FromHandle($mainHandle)
    $dock = Wait-ForWindowElement -Window $mainWindow -Name 'Dock floating panels' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    if ($dock.Current.ProcessId -ne $Process.Id -or -not $dock.Current.IsEnabled) {
        throw 'Dock floating panels is disabled or not owned by CANexus Studio.'
    }
    Invoke-WindowElement -Element $dock -Name 'Dock floating panels'
    Wait-ForTopLevelWindowClosed -Process $Process -Handle $floating -TimeoutSeconds $TimeoutSeconds

    $inspector = Wait-ForWindowElement -Window $mainWindow -Name 'Inspector' -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $inspector -Name 'Inspector'
    [void] (Wait-ForWindowElement -Window $mainWindow -Name 'Following Trace' `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    Wait-ForWindowElement -Window $mainWindow -Name 'Dock floating panels' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -Absent -TimeoutSeconds $TimeoutSeconds
    Add-Type -AssemblyName System.Windows.Forms
    $baselineHandles = [CanexusTopLevelWindows]::VisibleForProcess([uint32] $Process.Id)
    Invoke-RootDockingCommand -Process $Process -RootHandle $mainHandle -Name 'Float Inspector' -TimeoutSeconds $TimeoutSeconds
    $keyboardFloating = Wait-ForInspectorFloatingWindow -Process $Process `
        -MainWindowHandle $mainHandle -BaselineHandles $baselineHandles -TimeoutSeconds $TimeoutSeconds
    Invoke-RootDockingCommand -Process $Process -RootHandle $mainHandle -Name 'Dock Inspector' -TimeoutSeconds $TimeoutSeconds
    Wait-ForTopLevelWindowClosed -Process $Process -Handle $keyboardFloating -TimeoutSeconds $TimeoutSeconds
    $mainWindow = [System.Windows.Automation.AutomationElement]::FromHandle($mainHandle)
    [void] (Wait-ForWindowElement -Window $mainWindow -Name 'Inspector docked.' `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForFocusedNamedElement -Process $Process -ExpectedValue 'Commands (Ctrl+K)' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    if ([CanexusClipboardNative]::GetForegroundWindow() -ne $mainHandle) {
        throw 'The original root HWND did not regain foreground focus after redock.'
    }
    Write-Output "Windows native floating-panel acceptance passed: Inspector opened in HWND $floating and redocked into the original main window, then keyboard float/redock closed HWND $keyboardFloating and restored toolbar focus."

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

function Initialize-ClipboardNativeInput {
    if ('CanexusClipboardNative' -as [type]) {
        return
    }

    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class CanexusClipboardNative {
    [StructLayout(LayoutKind.Sequential)]
    private struct MouseInput {
        public int dx;
        public int dy;
        public uint mouseData;
        public uint flags;
        public uint time;
        public IntPtr extraInfo;
    }
    [StructLayout(LayoutKind.Sequential)]
    private struct Input {
        public uint type;
        public MouseInput mouse;
    }
    [StructLayout(LayoutKind.Sequential)]
    private struct Point {
        public int x;
        public int y;
    }
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] [return: MarshalAs(UnmanagedType.Bool)]
    public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("user32.dll")] [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool SetPhysicalCursorPos(int x, int y);
    [DllImport("user32.dll")] [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool GetPhysicalCursorPos(out Point point);
    [DllImport("user32.dll")] private static extern IntPtr WindowFromPhysicalPoint(Point point);
    [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint processId);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern uint SendInput(uint count, Input[] inputs, int inputSize);
    [DllImport("user32.dll")] public static extern uint GetClipboardSequenceNumber();

    public static bool MoveCursorTo(int x, int y) {
        return SetPhysicalCursorPos(x, y);
    }
    public static bool CursorIsAt(int x, int y) {
        Point actual;
        return GetPhysicalCursorPos(out actual) && actual.x == x && actual.y == y;
    }
    public static uint WindowProcessIdAt(int x, int y) {
        uint processId;
        var window = WindowFromPhysicalPoint(new Point { x = x, y = y });
        if (window == IntPtr.Zero) return 0;
        GetWindowThreadProcessId(window, out processId);
        return processId;
    }
    public static uint RightClick() {
        var inputs = new Input[2];
        inputs[0].mouse.flags = 0x0008; // MOUSEEVENTF_RIGHTDOWN
        inputs[1].mouse.flags = 0x0010; // MOUSEEVENTF_RIGHTUP
        return SendInput(2, inputs, Marshal.SizeOf(typeof(Input)));
    }
}
'@
}

function Assert-ClipboardWindowForeground {
    param([System.Diagnostics.Process] $Process)

    $Process.Refresh()
    if ($Process.HasExited -or $Process.MainWindowHandle -eq [IntPtr]::Zero) {
        throw 'CANexus Studio exited or lost its window during clipboard acceptance.'
    }
    $window = Get-ApplicationWindow -Process $Process
    if ($null -eq $window -or $window.Current.ProcessId -ne $Process.Id) {
        throw "The clipboard test window is not owned by CANexus Studio PID $($Process.Id)."
    }
    if ([CanexusClipboardNative]::GetForegroundWindow() -ne $Process.MainWindowHandle) {
        throw 'Refusing clipboard-test mouse input because CANexus Studio is not the foreground window.'
    }
    return $window
}

function Bring-ClipboardWindowToForeground {
    param([System.Diagnostics.Process] $Process)

    $Process.Refresh()
    if ($Process.HasExited -or $Process.MainWindowHandle -eq [IntPtr]::Zero) {
        throw 'CANexus Studio exited or lost its window before clipboard acceptance.'
    }
    if ([CanexusClipboardNative]::GetForegroundWindow() -ne $Process.MainWindowHandle -and
        -not [CanexusClipboardNative]::SetForegroundWindow($Process.MainWindowHandle)) {
        throw 'Windows refused to foreground the CANexus Studio clipboard-test window; no mouse input was sent.'
    }
    $foregroundDeadline = [DateTime]::UtcNow.AddSeconds(3)
    while ([DateTime]::UtcNow -lt $foregroundDeadline -and
        [CanexusClipboardNative]::GetForegroundWindow() -ne $Process.MainWindowHandle) {
        Start-Sleep -Milliseconds 50
    }
    if ([CanexusClipboardNative]::GetForegroundWindow() -ne $Process.MainWindowHandle) {
        throw 'CANexus Studio did not become the foreground window; no mouse input was sent.'
    }
    [void] (Assert-ClipboardWindowForeground -Process $Process)
}

function Send-TargetRightClick {
    param(
        [System.Diagnostics.Process] $Process,
        [System.Windows.Automation.AutomationElement] $Element
    )

    $window = Assert-ClipboardWindowForeground -Process $Process
    $current = $Element.Current
    if ($current.ProcessId -ne $Process.Id -or $current.IsOffscreen -or
        $current.BoundingRectangle.Width -le 0 -or $current.BoundingRectangle.Height -le 0) {
        throw "Refusing right-click because the target is not a visible element owned by CANexus Studio PID $($Process.Id)."
    }
    $targetWindow = $window.Current.BoundingRectangle
    $bounds = $current.BoundingRectangle
    $left = [Math]::Max($bounds.X, $targetWindow.X)
    $top = [Math]::Max($bounds.Y, $targetWindow.Y)
    $right = [Math]::Min($bounds.Right, $targetWindow.Right)
    $bottom = [Math]::Min($bounds.Bottom, $targetWindow.Bottom)
    if ($right -le $left -or $bottom -le $top) {
        throw 'Refusing right-click because no part of the target lies inside the CANexus Studio window.'
    }

    # UIA bounds and FromPoint use physical screen coordinates. Use physical
    # Win32 hit testing and cursor APIs as well; the PowerShell host may have
    # different DPI awareness from CANexus Studio.
    # Accessibility bounds can include a clipped portion of a row or a screen
    # region covered by another window. Pick a point only after both native and
    # UIA hit tests agree that it belongs to this exact cell in CANexus Studio.
    $candidateFractions = @(0.5, 0.25, 0.75)
    $x = 0
    $y = 0
    $pointHit = '<no point passed native and UIA hit tests>'
    $nativeHits = @()
    $pointVerified = $false
    foreach ($vertical in $candidateFractions) {
        foreach ($horizontal in $candidateFractions) {
            $candidateX = [int] [Math]::Floor($left + (($right - $left) * $horizontal))
            $candidateY = [int] [Math]::Floor($top + (($bottom - $top) * $vertical))
            $nativeProcessId = [CanexusClipboardNative]::WindowProcessIdAt($candidateX, $candidateY)
            $nativeHits += "($candidateX,$candidateY) PID $nativeProcessId"
            if ($nativeProcessId -ne $Process.Id) {
                continue
            }
            try {
                $point = [System.Windows.Point]::new([double] $candidateX, [double] $candidateY)
                $hitElement = [System.Windows.Automation.AutomationElement]::FromPoint($point)
                if ($null -eq $hitElement) {
                    continue
                }
                $hit = $hitElement.Current
                $hitBounds = $hit.BoundingRectangle
                $pointHit = "{0} '{1}' PID {2} offscreen={3} bounds=({4:N0},{5:N0},{6:N0},{7:N0})" -f `
                    $hit.ControlType.ProgrammaticName, $hit.Name, $hit.ProcessId, $hit.IsOffscreen, `
                    $hitBounds.X, $hitBounds.Y, $hitBounds.Width, $hitBounds.Height
                if ($hit.ProcessId -eq $Process.Id -and -not $hit.IsOffscreen -and
                    [System.Windows.Automation.Automation]::Compare($Element, $hitElement) -and
                    $candidateX -ge $hitBounds.X -and $candidateX -lt $hitBounds.Right -and
                    $candidateY -ge $hitBounds.Y -and $candidateY -lt $hitBounds.Bottom) {
                    $x = $candidateX
                    $y = $candidateY
                    $pointVerified = $true
                    break
                }
            }
            catch [System.Windows.Automation.ElementNotAvailableException] {
                $pointHit = '<UIA target became unavailable during hit test>'
            }
        }
        if ($pointVerified) { break }
    }
    if (-not $pointVerified) {
        throw "Refusing right-click because no physical point inside '$($current.Name)' was confirmed in CANexus Studio PID $($Process.Id); native hits: $($nativeHits -join '; '); last UIA hit: $pointHit."
    }
    if (-not [CanexusClipboardNative]::MoveCursorTo($x, $y)) {
        throw 'Windows could not move the cursor to the UI Automation target.'
    }
    # Allow pointer entry to settle, then repeat both ownership checks immediately
    # before injection. A failed check sends no mouse button events.
    Start-Sleep -Milliseconds 100
    [void] (Assert-ClipboardWindowForeground -Process $Process)
    if (-not [CanexusClipboardNative]::CursorIsAt($x, $y) -or
        [CanexusClipboardNative]::WindowProcessIdAt($x, $y) -ne $Process.Id) {
        throw 'The physical cursor or target window changed while the pointer was settling; no right-click was sent.'
    }
    $settledPoint = [System.Windows.Point]::new([double] $x, [double] $y)
    $settledElement = [System.Windows.Automation.AutomationElement]::FromPoint($settledPoint)
    if ($null -eq $settledElement -or
        -not [System.Windows.Automation.Automation]::Compare($Element, $settledElement)) {
        throw 'The target cell changed while the pointer was settling; no right-click was sent.'
    }
    $targetBounds = $current.BoundingRectangle
    Write-Host ("Windows clipboard pointer: target {0} '{1}' PID {2} bounds=({3:N0},{4:N0},{5:N0},{6:N0}); confirmed point=({7},{8}); UIA point hit={9}" -f `
        $current.ControlType.ProgrammaticName, $current.Name, $current.ProcessId, `
        $targetBounds.X, $targetBounds.Y, $targetBounds.Width, $targetBounds.Height, $x, $y, $pointHit)
    [void] (Assert-ClipboardWindowForeground -Process $Process)
    if (-not [CanexusClipboardNative]::CursorIsAt($x, $y) -or
        [CanexusClipboardNative]::WindowProcessIdAt($x, $y) -ne $Process.Id) {
        throw 'The physical cursor or target window changed before input; no right-click was sent.'
    }
    if ([CanexusClipboardNative]::RightClick() -ne 2) {
        throw 'Windows did not accept both right mouse button events for the UI Automation target.'
    }
    [void] (Assert-ClipboardWindowForeground -Process $Process)
}

function Invoke-OwnedWindowElement {
    param(
        [System.Diagnostics.Process] $Process,
        [System.Windows.Automation.AutomationElement] $Element,
        [string] $Name
    )

    [void] (Assert-ClipboardWindowForeground -Process $Process)
    if ($Element.Current.ProcessId -ne $Process.Id -or -not $Element.Current.IsEnabled) {
        throw "Refusing to invoke '$Name' because it is disabled or not owned by CANexus Studio PID $($Process.Id)."
    }
    Invoke-WindowElement -Element $Element -Name $Name
    [void] (Assert-ClipboardWindowForeground -Process $Process)
}

function Find-FirstChronologicalIdCell {
    param(
        [System.Diagnostics.Process] $Process,
        [int] $TimeoutSeconds
    )

    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    while ([DateTime]::UtcNow -lt $deadline) {
        $window = Get-ApplicationWindow -Process $Process
        if ($null -ne $window -and $window.Current.ProcessId -eq $Process.Id) {
            $sequenceHeaderName = 'Sequence ' + [char] 0x2191
            $sequenceHeader = Find-WindowElement -Window $window -Name $sequenceHeaderName `
                -ControlType ([System.Windows.Automation.ControlType]::Button)
            if ($null -eq $sequenceHeader) {
                Start-Sleep -Milliseconds 100
                continue
            }
            $headerBottom = $sequenceHeader.Current.BoundingRectangle.Bottom
            $cells = @(
                foreach ($element in (Get-RawWindowDescendants -Window $window)) {
                    try {
                        $current = $element.Current
                        $bounds = $current.BoundingRectangle
                        if ($current.ProcessId -eq $Process.Id -and
                            $current.ControlType -eq [System.Windows.Automation.ControlType]::Text -and
                            $current.Name -ceq '123' -and -not $current.IsOffscreen -and
                            $bounds.Width -gt 0 -and $bounds.Height -gt 0 -and
                            $bounds.Y -ge $headerBottom) {
                            [pscustomobject]@{ Element = $element; Top = $bounds.Y; Left = $bounds.X }
                        }
                    }
                    catch [System.Windows.Automation.ElementNotAvailableException] {
                    }
                }
            )
            if ($cells.Count -gt 0) {
                return ($cells | Sort-Object Top, Left | Select-Object -First 1).Element
            }
        }
        Start-Sleep -Milliseconds 100
    }
    throw "Timed out after $TimeoutSeconds seconds waiting for the first visible CAN ID 123 cell in the CANexus Studio window."
}

function Wait-ForClipboardTextChange {
    param(
        [uint32] $PreviousSequence,
        [string] $ExpectedText,
        [string] $Phase,
        [int] $TimeoutSeconds
    )

    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    $sequenceChanged = $false
    $lastReadError = $null
    while ([DateTime]::UtcNow -lt $deadline) {
        $sequenceChanged = [CanexusClipboardNative]::GetClipboardSequenceNumber() -ne $PreviousSequence
        if ($sequenceChanged) {
            try {
                if ((Get-Clipboard -Raw -ErrorAction Stop) -ceq $ExpectedText) {
                    return
                }
            }
            catch {
                $lastReadError = $_.Exception.Message
            }
        }
        Start-Sleep -Milliseconds 100
    }
    $detail = if ($null -eq $lastReadError) { '' } else { " Last clipboard read error: $lastReadError" }
    throw "The system clipboard did not change to the expected text during '$Phase' within $TimeoutSeconds seconds (sequence changed: $sequenceChanged).$detail"
}

function Get-AccessibleElementName {
    param([System.Windows.Automation.AutomationElement] $Element)

    $current = $Element.Current
    if (-not [string]::IsNullOrWhiteSpace($current.Name)) {
        return $current.Name
    }
    if ($null -ne $current.LabeledBy) {
        return $current.LabeledBy.Current.Name
    }
    return ''
}

function Get-OwnedFocusedElement {
    param([System.Diagnostics.Process] $Process)

    try {
        $focused = [System.Windows.Automation.AutomationElement]::FocusedElement
        if ($null -ne $focused -and $focused.Current.ProcessId -eq $Process.Id) {
            return $focused
        }
    }
    catch [System.Windows.Automation.ElementNotAvailableException] {
    }
    return $null
}

function Assert-KeyboardTarget {
    param([System.Diagnostics.Process] $Process)

    $Process.Refresh()
    if ($Process.HasExited -or $Process.MainWindowHandle -eq [IntPtr]::Zero) {
        throw 'CANexus Studio exited or lost its window during keyboard acceptance.'
    }
    $foreground = [CanexusKeyboardNative]::GetForegroundWindow()
    if ($foreground -ne $Process.MainWindowHandle) {
        throw 'Refusing to send a key because CANexus Studio is not the foreground window.'
    }
    if ($null -eq (Get-OwnedFocusedElement -Process $Process)) {
        throw 'Refusing to send a key because UI Automation does not report focus inside CANexus Studio.'
    }
}

function Send-TargetKey {
    param(
        [System.Diagnostics.Process] $Process,
        [string] $Keys
    )

    Assert-KeyboardTarget -Process $Process
    [System.Windows.Forms.SendKeys]::SendWait($Keys)
    if ([CanexusKeyboardNative]::GetForegroundWindow() -ne $Process.MainWindowHandle) {
        throw 'CANexus Studio lost foreground ownership while sending keyboard input.'
    }
}

function Wait-ForFocusedElement {
    param(
        [System.Diagnostics.Process] $Process,
        [int] $TimeoutSeconds
    )

    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    while ([DateTime]::UtcNow -lt $deadline) {
        $focused = Get-OwnedFocusedElement -Process $Process
        if ($null -ne $focused) {
            return $focused
        }
        Start-Sleep -Milliseconds 50
    }
    throw "UI Automation did not report focus inside CANexus Studio within $TimeoutSeconds seconds."
}

function Wait-ForFocusedNamedElement {
    param(
        [System.Diagnostics.Process] $Process,
        [string] $ExpectedValue,
        [ValidateSet('Name', 'HelpText')]
        [string] $Property = 'Name',
        [System.Windows.Automation.ControlType] $ControlType,
        [int] $TimeoutSeconds
    )

    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    while ([DateTime]::UtcNow -lt $deadline) {
        try {
            $focused = Get-OwnedFocusedElement -Process $Process
            if ($null -ne $focused) {
                $current = $focused.Current
                $value = if ($Property -eq 'HelpText') {
                    $current.HelpText
                }
                else {
                    Get-AccessibleElementName -Element $focused
                }
                if ($current.ControlType -eq $ControlType -and $value -ceq $ExpectedValue) {
                    return $focused
                }
            }
        }
        catch [System.Windows.Automation.ElementNotAvailableException] {
            # UIA may invalidate a focused proxy between obtaining it and
            # reading Current; retry until the bounded deadline.
        }
        Start-Sleep -Milliseconds 50
    }
    throw "UI Automation did not focus an element with $Property '$ExpectedValue' ($($ControlType.ProgrammaticName)) within $TimeoutSeconds seconds."
}

function Focus-TargetByTab {
    param(
        [System.Diagnostics.Process] $Process,
        [string] $Name,
        [System.Windows.Automation.ControlType] $ControlType,
        [int] $TimeoutSeconds
    )

    $seen = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
    $focused = Wait-ForFocusedElement -Process $Process -TimeoutSeconds $TimeoutSeconds
    $limit = 400
    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    $key = '{TAB}'
    $navigationTimer = [System.Diagnostics.Stopwatch]::StartNew()
    $recentFocus = [System.Collections.Generic.List[string]]::new()
    for ($index = 0; $index -lt $limit -and [DateTime]::UtcNow -lt $deadline; $index++) {
        $current = $focused.Current
        $focusId = [string]::Join(',', $focused.GetRuntimeId())
        $focusName = Get-AccessibleElementName -Element $focused
        $recentFocus.Add(('{0} | {1}' -f $current.ControlType.ProgrammaticName, $focusName))
        if ($recentFocus.Count -gt 12) { $recentFocus.RemoveAt(0) }
        if (-not $seen.Add($focusId)) {
            throw "Keyboard Tab traversal repeated focus before finding '$Name' after $index transitions. Recent UIA focus: $($recentFocus -join ' -> ')"
        }
        if ($focusName -ceq $Name -and $current.ControlType -eq $ControlType) {
            Write-Host ("Keyboard acceptance: Tab reached '{0}' after {1} focus transitions in {2:F1} seconds." -f $Name, $index, $navigationTimer.Elapsed.TotalSeconds)
            return $focused
        }

        Send-TargetKey -Process $Process -Keys $key
        $previousId = $focusId
        $focusDeadline = [DateTime]::UtcNow.AddMilliseconds(500)
        if ($focusDeadline -gt $deadline) { $focusDeadline = $deadline }
        do {
            Start-Sleep -Milliseconds 25
            $focused = Get-OwnedFocusedElement -Process $Process
            if ($null -ne $focused) {
                $nextId = [string]::Join(',', $focused.GetRuntimeId())
                if ($nextId -ne $previousId) { break }
            }
        } while ([DateTime]::UtcNow -lt $focusDeadline)
        if ($null -eq $focused -or $nextId -eq $previousId) {
            throw "Keyboard Tab did not move focus while searching for '$Name' after $index transitions. Recent UIA focus: $($recentFocus -join ' -> ')"
        }
    }
    throw "Keyboard Tab did not reach '$Name' within $TimeoutSeconds seconds or $limit focus changes (completed $index transitions in $($navigationTimer.Elapsed.TotalSeconds) seconds). Recent UIA focus: $($recentFocus -join ' -> ')"
}

function Wait-ForAcceptedEvents {
    param(
        [System.Diagnostics.Process] $Process,
        [int] $MinimumAccepted,
        [int] $TimeoutSeconds
    )

    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    $acceptedPattern = '^Accepted\s+(\d+)\s+RAM rejected'
    $lastAccepted = 0
    while ([DateTime]::UtcNow -lt $deadline) {
        $window = Get-ApplicationWindow -Process $Process
        if ($null -ne $window) {
            foreach ($element in (Get-RawWindowDescendants -Window $window)) {
                try {
                    if ($element.Current.Name -match $acceptedPattern) {
                        $lastAccepted = [int] $Matches[1]
                        if ($lastAccepted -ge $MinimumAccepted) {
                            return $lastAccepted
                        }
                    }
                }
                catch [System.Windows.Automation.ElementNotAvailableException] {
                }
            }
        }
        Start-Sleep -Milliseconds 100
    }
    throw "Capture did not reach $MinimumAccepted accepted events within $TimeoutSeconds seconds (last UIA value: $lastAccepted)."
}

function Wait-ForNameMatch {
    # Waits until an element whose UIA name matches $Pattern appears (or, with
    # -Absent, until none is left). Used for the dynamic unseen-count label.
    param(
        [System.Diagnostics.Process] $Process,
        [string] $Pattern,
        [switch] $Absent,
        [int] $TimeoutSeconds
    )

    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    while ([DateTime]::UtcNow -lt $deadline) {
        $window = Get-ApplicationWindow -Process $Process
        if ($null -ne $window) {
            $found = $null
            foreach ($element in (Get-RawWindowDescendants -Window $window)) {
                try {
                    if ($element.Current.Name -match $Pattern) {
                        $found = $element.Current.Name
                        break
                    }
                }
                catch [System.Windows.Automation.ElementNotAvailableException] {
                }
            }
            if ($Absent -and $null -eq $found) { return }
            if (!$Absent -and $null -ne $found) { return $found }
        }
        Start-Sleep -Milliseconds 100
    }
    $expected = if ($Absent) { 'to disappear' } else { 'to appear' }
    throw "Timed out after $TimeoutSeconds seconds waiting for a name matching '$Pattern' $expected in CANexus Studio."
}

function Wait-ForInspectorSelection {
    param(
        [System.Diagnostics.Process] $Process,
        [int] $Sequence,
        [int] $TimeoutSeconds
    )

    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    $sequencePattern = '^Sequence {0}\D+\d+ ms$' -f [regex]::Escape([string] $Sequence)
    while ([DateTime]::UtcNow -lt $deadline) {
        $window = Get-ApplicationWindow -Process $Process
        if ($null -eq $window) {
            Start-Sleep -Milliseconds 100
            continue
        }
        foreach ($element in (Get-RawWindowDescendants -Window $window)) {
            try {
                $name = $element.Current.Name
                if ($name -match $sequencePattern) {
                    return $name
                }
            }
            catch [System.Windows.Automation.ElementNotAvailableException] {
            }
        }
        Start-Sleep -Milliseconds 100
    }

    $diagnostics = [System.Collections.Generic.List[string]]::new()
    $inspectorLabels = [System.Collections.Generic.List[string]]::new()
    $sequenceRows = [System.Collections.Generic.List[string]]::new()
    $window = Get-ApplicationWindow -Process $Process
    if ($null -eq $window) {
        $diagnostics.Add('Application window unavailable.')
    }
    else {
        foreach ($element in (Get-RawWindowDescendants -Window $window)) {
            try {
                $current = $element.Current
                $name = $current.Name
                if ($name -match '^(Sequence|0x)') {
                    $inspectorLabels.Add(('Observed Inspector label: {0}' -f $name))
                }
                if ($sequenceRows.Count -lt 20 -and
                    $current.ControlType -eq [System.Windows.Automation.ControlType]::Button -and
                    $name -match '^\d+$') {
                    $selectedState = 'unknown'
                    $selectionPattern = $null
                    if ($element.TryGetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern, [ref] $selectionPattern)) {
                        $selectedState = [string] ([System.Windows.Automation.SelectionItemPattern] $selectionPattern).Current.IsSelected
                    }
                    $sequenceRows.Add(('Sequence row button {0}; selected={1}; focused={2}' -f `
                        $name, $selectedState, $current.HasKeyboardFocus))
                }
            }
            catch [System.Windows.Automation.ElementNotAvailableException] {
            }
        }
        foreach ($label in $inspectorLabels) { $diagnostics.Add($label) }
        foreach ($row in $sequenceRows) { $diagnostics.Add($row) }
    }

    $focused = Get-OwnedFocusedElement -Process $Process
    if ($null -eq $focused) {
        $diagnostics.Add('Focused UIA element is not owned by the application process.')
    }
    else {
        try {
            $current = $focused.Current
            $diagnostics.Add(('Focused element: {0} | {1}' -f $current.ControlType.ProgrammaticName, (Get-AccessibleElementName -Element $focused)))
        }
        catch [System.Windows.Automation.ElementNotAvailableException] {
            $diagnostics.Add('Focused UIA element became unavailable while collecting diagnostics.')
        }
    }

    $detail = if ($diagnostics.Count -eq 0) { '<no relevant UIA labels or rows observed>' } else { $diagnostics -join [Environment]::NewLine }
    throw "Inspector did not report exact sequence $Sequence within $TimeoutSeconds seconds.`nRead-only UIA diagnostics:`n$detail"
}

function Focus-SequenceRowByTab {
    param(
        [System.Diagnostics.Process] $Process,
        [int] $TimeoutSeconds
    )

    $seen = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
    $focused = Wait-ForFocusedElement -Process $Process -TimeoutSeconds $TimeoutSeconds
    for ($index = 0; $index -lt 400; $index++) {
        $current = $focused.Current
        $focusId = [string]::Join(',', $focused.GetRuntimeId())
        if (-not $seen.Add($focusId)) {
            throw 'Keyboard Tab traversal repeated focus before reaching a visible sequence row.'
        }
        $name = Get-AccessibleElementName -Element $focused
        if ($current.ControlType -eq [System.Windows.Automation.ControlType]::Button -and $name -match '^\d+$') {
            return [pscustomobject]@{ Element = $focused; Sequence = [int] $name }
        }

        Send-TargetKey -Process $Process -Keys '{TAB}'
        $previousId = $focusId
        $deadline = [DateTime]::UtcNow.AddSeconds(2)
        do {
            Start-Sleep -Milliseconds 50
            $focused = Get-OwnedFocusedElement -Process $Process
            if ($null -ne $focused) {
                $nextId = [string]::Join(',', $focused.GetRuntimeId())
                if ($nextId -ne $previousId) { break }
            }
        } while ([DateTime]::UtcNow -lt $deadline)
        if ($null -eq $focused -or $nextId -eq $previousId) {
            throw 'Keyboard Tab did not move focus while searching for a visible sequence row.'
        }
    }
    throw 'Keyboard Tab did not reach a visible sequence row within 400 focus changes.'
}

function Wait-ForMatchingRows {
    param(
        [System.Diagnostics.Process] $Process,
        [int] $TimeoutSeconds
    )

    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    while ([DateTime]::UtcNow -lt $deadline) {
        $window = Get-ApplicationWindow -Process $Process
        if ($null -eq $window) {
            Start-Sleep -Milliseconds 100
            continue
        }
        $sequences = @(
            foreach ($element in (Get-RawWindowDescendants -Window $window)) {
                try {
                    $current = $element.Current
                    $name = Get-AccessibleElementName -Element $element
                    if ($current.ControlType -eq [System.Windows.Automation.ControlType]::Button -and
                        -not $current.IsOffscreen -and $name -match '^\d+
        Start-Sleep -Milliseconds 100
    }
    throw "The CAN ID filter did not produce visible matching rows within $TimeoutSeconds seconds."
}

function Invoke-KeyboardOnlyAcceptance {
    param(
        [System.Diagnostics.Process] $Process,
        [int] $TimeoutSeconds
    )

    # Keep keyboard traversal in the primary Trace. The separate UIA check
    # verifies both Trace panels; this fixture tests filtered row selection.
    # Hosted UIA round trips can take several seconds each. Two runs timed
    # out at 30 s while Tab still advanced normally through the filter fields
    # before the Sequence header. Keep the 400-transition cap, per-transition
    # focus/ownership assertions and exact target; allow a bounded CI budget
    # for the traversal itself, not a product responsiveness target.
    $navigationTimeout = [Math]::Max($TimeoutSeconds, 90)
    [void] (Focus-TargetByTab -Process $Process -Name 'Workspace panels' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $navigationTimeout)
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Focus-TargetByTab -Process $Process -Name 'Hide Comparison Trace' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $navigationTimeout)
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Wait-ForApplicationElement -Process $Process -Name 'Show Comparison Trace' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys '{ESC}{TAB}'
    [void] (Wait-ForFocusedElement -Process $Process -TimeoutSeconds $TimeoutSeconds)

    [void] (Focus-TargetByTab -Process $Process -Name 'Start' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Wait-ForApplicationElement -Process $Process -Name 'Capturing' `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)

    # Eight accepted frames include fixture sequences 0 and 4 (CAN ID 0x123)
    # while keeping the frozen table and keyboard focus path deterministic.
    $accepted = Wait-ForAcceptedEvents -Process $Process -MinimumAccepted 8 -TimeoutSeconds $TimeoutSeconds
    Write-Host ("Keyboard acceptance: observed {0} accepted events; freezing the view." -f $accepted)
    # Freeze is now inside the Trace pane rather than the top toolbar.
    # Use the same bounded traversal budget as Jump to Live and the filters;
    # activation and capture-continuity checks retain their original deadlines.
    [void] (Focus-TargetByTab -Process $Process -Name 'Freeze view' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $navigationTimeout)
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Wait-ForApplicationElement -Process $Process -Name 'View frozen' `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    # A frozen view is paused: capture keeps accepting events and the view
    # shows an unseen count (REQ-TRACE-023/054).
    $unseen = Wait-ForNameMatch -Process $Process -Pattern '^\d+ new since pause' -TimeoutSeconds $TimeoutSeconds
    [void] (Wait-ForAcceptedEvents -Process $Process -MinimumAccepted ($accepted + 4) -TimeoutSeconds $TimeoutSeconds)
    Write-Host ("Keyboard acceptance: frozen view shows unseen count '{0}' while capture continues." -f $unseen)

    # Reset focus to egui's first interested widget before moving into Trace.
    Send-TargetKey -Process $Process -Keys '{ESC}{TAB}'
    [void] (Wait-ForFocusedElement -Process $Process -TimeoutSeconds $TimeoutSeconds)
    $canIdNavigationTimeout = $navigationTimeout

    # Verify the keyboard context-menu route on the first sortable header, then
    # restore the usual first-widget focus before the mask/Inspector proof.
    $sequenceHeaderName = 'Sequence ' + [char] 0x2191
    [void] (Focus-TargetByTab -Process $Process -Name $sequenceHeaderName `
        -ControlType ([System.Windows.Automation.ControlType]::Button) `
        -TimeoutSeconds $canIdNavigationTimeout)
    # Sort through the keyboard: Space on the focused header toggles the
    # direction, a second Space restores it (same widget, renamed on change).
    $descendingHeaderName = 'Sequence ' + [char] 0x2193
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Wait-ForApplicationElement -Process $Process -Name $descendingHeaderName `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys ' '
    # The Comparison panel (when shown) also has an ascending Sequence header,
    # so require the descending name to be gone before trusting the ascending one.
    Wait-ForWindowElement -Window (Get-ApplicationWindow -Process $Process) -Name $descendingHeaderName `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -Absent -TimeoutSeconds $TimeoutSeconds
    [void] (Wait-ForApplicationElement -Process $Process -Name $sequenceHeaderName `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    Write-Host 'Keyboard acceptance: Space on the Sequence header sorted descending and back.'
    Send-TargetKey -Process $Process -Keys '+{F10}'
    [void] (Wait-ForFocusedNamedElement -Process $Process `
        -ExpectedValue 'Column filter expression' `
        -ControlType ([System.Windows.Automation.ControlType]::Edit) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys '{ESC}'
    [void] (Wait-ForFocusedNamedElement -Process $Process `
        -ExpectedValue $sequenceHeaderName `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys '{ESC}{TAB}'
    [void] (Wait-ForFocusedElement -Process $Process -TimeoutSeconds $TimeoutSeconds)

    [void] (Focus-TargetByTab -Process $Process -Name 'CAN ID' `
        -ControlType ([System.Windows.Automation.ControlType]::Edit) -TimeoutSeconds $canIdNavigationTimeout)
    Send-TargetKey -Process $Process -Keys '^a'
    Send-TargetKey -Process $Process -Keys '120/7F0'
    Send-TargetKey -Process $Process -Keys '{TAB}'
    [void] (Wait-ForMatchingRows -Process $Process -TimeoutSeconds $TimeoutSeconds)

    $selectedRow = Focus-SequenceRowByTab -Process $Process -TimeoutSeconds $TimeoutSeconds
    if (($selectedRow.Sequence % 4) -ne 0) {
        throw "Mask 120/7F0 selected unexpected sequence $($selectedRow.Sequence); expected a 0x123 fixture frame."
    }
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Wait-ForApplicationElement -Process $Process -Name '0x123' `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForInspectorSelection -Process $Process -Sequence $selectedRow.Sequence -TimeoutSeconds $TimeoutSeconds)

    Write-Host ("Keyboard acceptance: Inspector verified selected sequence {0} / 0x123; verifying Jump to Live." -f $selectedRow.Sequence)
    $beforeJump = Wait-ForAcceptedEvents -Process $Process -MinimumAccepted 8 -TimeoutSeconds $TimeoutSeconds
    Send-TargetKey -Process $Process -Keys '{ESC}{TAB}'
    [void] (Wait-ForFocusedElement -Process $Process -TimeoutSeconds $TimeoutSeconds)
    [void] (Focus-TargetByTab -Process $Process -Name 'Jump to Live' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $navigationTimeout)
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Wait-ForApplicationElement -Process $Process -Name 'Freeze view' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForApplicationElement -Process $Process -Name 'Capturing' `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForAcceptedEvents -Process $Process -MinimumAccepted ($beforeJump + 2) -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForMatchingRows -Process $Process -TimeoutSeconds $TimeoutSeconds)
    # Jump to Live resumes following, so the unseen count must be gone.
    Wait-ForNameMatch -Process $Process -Pattern '^(Up to )?\d+ new since pause' -Absent -TimeoutSeconds $TimeoutSeconds
    Write-Host 'Keyboard acceptance: Jump to Live resumed the view without stopping capture.'

    # In pinned egui, Escape clears widget focus and the following Tab with no
    # focus selects the first interested widget. Send both under one guard so
    # keyboard ownership cannot change between these navigation keys.
    Send-TargetKey -Process $Process -Keys '{ESC}{TAB}'
    [void] (Wait-ForFocusedElement -Process $Process -TimeoutSeconds $TimeoutSeconds)
    [void] (Focus-TargetByTab -Process $Process -Name 'Stop' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Wait-ForApplicationElement -Process $Process -Name 'Stopped' `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    return $selectedRow.Sequence
}

function Invoke-CommandPaletteOnlyAcceptance {
    param(
        [System.Diagnostics.Process] $Process,
        [int] $TimeoutSeconds
    )

    $paletteInstructions = 'Search commands - Up/Down to select - Enter to run - Esc to close'

    # Normalize only this process's in-memory workspace, then create a visible
    # state change for the harmless Reset workspace panels command to undo.
    $navigationTimeout = [Math]::Max($TimeoutSeconds, 45)
    [void] (Focus-TargetByTab -Process $Process -Name 'Reset panels' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $navigationTimeout)
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Focus-TargetByTab -Process $Process -Name 'Workspace panels' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $navigationTimeout)
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Focus-TargetByTab -Process $Process -Name 'Hide Inspector' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $navigationTimeout)
    Send-TargetKey -Process $Process -Keys ' '
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window -Name 'Show Inspector' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)

    # Reset navigation to the first toolbar control, as in the passing
    # keyboard-only phase, before seeking the Commands button.
    Send-TargetKey -Process $Process -Keys '{ESC}{TAB}'
    [void] (Wait-ForFocusedElement -Process $Process -TimeoutSeconds $TimeoutSeconds)
    [void] (Focus-TargetByTab -Process $Process -Name 'Commands (Ctrl+K)' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $navigationTimeout)
    Send-TargetKey -Process $Process -Keys '^{k}'
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window `
        -Name $paletteInstructions `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForFocusedNamedElement -Process $Process -ExpectedValue 'Type a command' -Property HelpText `
        -ControlType ([System.Windows.Automation.ControlType]::Edit) -TimeoutSeconds $TimeoutSeconds)

    Send-TargetKey -Process $Process -Keys '{ESC}'
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window `
        -Name $paletteInstructions `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -Absent -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForFocusedNamedElement -Process $Process -ExpectedValue 'Commands (Ctrl+K)' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window -Name 'Show Inspector' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)

    # The query has one matching, harmless layout command. Enter must execute
    # it, close the palette, and restore the default Inspector pane.
    Send-TargetKey -Process $Process -Keys '^{k}'
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window `
        -Name $paletteInstructions `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForFocusedNamedElement -Process $Process -ExpectedValue 'Type a command' -Property HelpText `
        -ControlType ([System.Windows.Automation.ControlType]::Edit) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys 'Reset workspace panels'
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window -Name 'Reset workspace panels' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys '{ENTER}'
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window `
        -Name $paletteInstructions `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -Absent -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForFocusedNamedElement -Process $Process -ExpectedValue 'Commands (Ctrl+K)' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window -Name 'Hide Inspector' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForWindowElement -Window $window -Name 'Show Inspector' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -Absent -TimeoutSeconds $TimeoutSeconds)

    # The compact shell opens configuration through the same command palette.
    [void] (Wait-ForWindowElement -Window $window -Name 'Project file' `
        -ControlType ([System.Windows.Automation.ControlType]::Edit) -Absent -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys '^{k}'
    [void] (Wait-ForFocusedNamedElement -Process $Process -ExpectedValue 'Type a command' -Property HelpText `
        -ControlType ([System.Windows.Automation.ControlType]::Edit) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys 'Project setup'
    Send-TargetKey -Process $Process -Keys '{ENTER}'
    [void] (Wait-ForApplicationElement -Process $Process -Name 'Project file' `
        -ControlType ([System.Windows.Automation.ControlType]::Edit) -TimeoutSeconds $TimeoutSeconds)
    $closeSetup = Wait-ForApplicationElement -Process $Process -Name 'Close setup' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $closeSetup -Name 'Close setup'
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window -Name 'Project file' `
        -ControlType ([System.Windows.Automation.ControlType]::Edit) -Absent -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForFocusedNamedElement -Process $Process -ExpectedValue 'Project setup' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)

    # About must report the installed executable's identity and dismiss via Esc.
    $info = & ($Process.MainModule.FileName) --build-info | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0 -or $info.version -notmatch '^\d+\.\d+\.\d+\.\d+$') {
        throw 'Installed executable did not report a four-part version'
    }
    $versionLabel = "Version: $($info.version)"
    $about = Wait-ForApplicationElement -Process $Process -Name 'About' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $about -Name 'About'
    [void] (Wait-ForApplicationElement -Process $Process -Name $versionLabel `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForApplicationElement -Process $Process -Name "Git commit: $($info.commit)" `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys '{ESC}'
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window -Name $versionLabel `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -Absent -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForFocusedNamedElement -Process $Process -ExpectedValue 'About' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys '^{k}'
    [void] (Wait-ForFocusedNamedElement -Process $Process -ExpectedValue 'Type a command' -Property HelpText `
        -ControlType ([System.Windows.Automation.ControlType]::Edit) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys 'About CANexus Studio'
    Send-TargetKey -Process $Process -Keys '{ENTER}'
    [void] (Wait-ForApplicationElement -Process $Process -Name $versionLabel `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    $closeAbout = Wait-ForApplicationElement -Process $Process -Name 'Close About' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $closeAbout -Name 'Close About'
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window -Name $versionLabel `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -Absent -TimeoutSeconds $TimeoutSeconds)
}

function Invoke-TraceClipboardOnlyAcceptance {
    param(
        [System.Diagnostics.Process] $Process,
        [int] $TimeoutSeconds
    )

    Initialize-ClipboardNativeInput
    Bring-ClipboardWindowToForeground -Process $Process
    $filterButton = Wait-ForApplicationElement -Process $Process -Name 'Filters' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $filterButton -Name 'Filters'
    [void] (Wait-ForCanIdInput -Process $Process -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForFocusedElement -Process $Process -TimeoutSeconds $TimeoutSeconds)

    [void] (Assert-ClipboardWindowForeground -Process $Process)
    $window = Get-ApplicationWindow -Process $Process
    $panels = Wait-ForWindowElement -Window $window -Name 'Workspace panels' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    Invoke-OwnedWindowElement -Process $Process -Element $panels -Name 'Workspace panels'
    [void] (Wait-ForWindowElement -Window $window -Name 'Hide Comparison Trace' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    $hideComparison = Find-WindowElement -Window $window -Name 'Hide Comparison Trace' `
        -ControlType ([System.Windows.Automation.ControlType]::Button)
    if ($null -ne $hideComparison) {
        Invoke-OwnedWindowElement -Process $Process -Element $hideComparison -Name 'Hide Comparison Trace'
        [void] (Wait-ForApplicationElement -Process $Process -Name 'Show Comparison Trace' `
            -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    }

    [void] (Assert-ClipboardWindowForeground -Process $Process)
    Disable-TraceFollow -Process $Process -TimeoutSeconds $TimeoutSeconds
    [void] (Assert-ClipboardWindowForeground -Process $Process)

    # Keep one Trace and its default visible columns so the expected first
    # chronological row is deterministic: Follow stays Off, the scroll viewport
    # remains at the top, and sequence 0 is CAN ID 123 with bytes 12 34.
    # This phase launches with a private empty LOCALAPPDATA root, so startup
    # defaults are deterministic; Follow is explicitly disabled above.

    $start = Wait-ForApplicationElement -Process $Process -Name 'Start' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    Invoke-OwnedWindowElement -Process $Process -Element $start -Name 'Start'
    [void] (Wait-ForApplicationElement -Process $Process -Name 'Capturing' `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForAcceptedEvents -Process $Process -MinimumAccepted 8 -TimeoutSeconds $TimeoutSeconds)
    $stop = Wait-ForApplicationElement -Process $Process -Name 'Stop' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    Invoke-OwnedWindowElement -Process $Process -Element $stop -Name 'Stop'
    [void] (Wait-ForApplicationElement -Process $Process -Name 'Stopped' `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)

    $cell = Find-FirstChronologicalIdCell -Process $Process -TimeoutSeconds $TimeoutSeconds
    $window = Assert-ClipboardWindowForeground -Process $Process
    $previousSequence = [CanexusClipboardNative]::GetClipboardSequenceNumber()
    Write-Host 'Windows clipboard proof: opening first cell-copy menu.'
    Send-TargetRightClick -Process $Process -Element $cell
    $copyCell = Wait-ForWindowElement -Window (Get-ApplicationWindow -Process $Process) `
        -Name 'Copy cell' -ControlType ([System.Windows.Automation.ControlType]::Button) `
        -TimeoutSeconds $TimeoutSeconds
    Write-Host 'Windows clipboard proof: first cell-copy menu appeared.'
    Invoke-OwnedWindowElement -Process $Process -Element $copyCell -Name 'Copy cell'
    [void] (Wait-ForWindowElement -Window (Get-ApplicationWindow -Process $Process) `
        -Name 'Copy cell' -ControlType ([System.Windows.Automation.ControlType]::Button) `
        -Absent -TimeoutSeconds $TimeoutSeconds)
    Wait-ForClipboardTextChange -PreviousSequence $previousSequence -ExpectedText '123' -Phase 'first cell copy' `
        -TimeoutSeconds $TimeoutSeconds

    # Reacquire the live cell after the first popup, then verify the exact
    # visible six-column TSV without changing or clearing any prior clipboard.
    $cell = Find-FirstChronologicalIdCell -Process $Process -TimeoutSeconds $TimeoutSeconds
    $previousSequence = [CanexusClipboardNative]::GetClipboardSequenceNumber()
    Write-Host 'Windows clipboard proof: opening second displayed-row menu.'
    Send-TargetRightClick -Process $Process -Element $cell
    $copyRow = Wait-ForWindowElement -Window (Get-ApplicationWindow -Process $Process) `
        -Name 'Copy displayed row (TSV)' -ControlType ([System.Windows.Automation.ControlType]::Button) `
        -TimeoutSeconds $TimeoutSeconds
    Write-Host 'Windows clipboard proof: second displayed-row menu appeared.'
    Invoke-OwnedWindowElement -Process $Process -Element $copyRow -Name 'Copy displayed row (TSV)'
    [void] (Wait-ForWindowElement -Window (Get-ApplicationWindow -Process $Process) `
        -Name 'Copy displayed row (TSV)' -ControlType ([System.Windows.Automation.ControlType]::Button) `
        -Absent -TimeoutSeconds $TimeoutSeconds)
    $expectedRow = "0`t0.000`tCAN 1`t123`tClassic`t12 34"
    Wait-ForClipboardTextChange -PreviousSequence $previousSequence -ExpectedText $expectedRow -Phase 'displayed row copy' `
        -TimeoutSeconds $TimeoutSeconds
}

try {
    if ($ClipboardOnly) {
        $candidateDirectory = Join-Path ([System.IO.Path]::GetTempPath()) `
            ('canexus-clipboard-' + [Guid]::NewGuid().ToString('N'))
        [void] (New-Item -ItemType Directory -Path $candidateDirectory)
        $clipboardStateDirectory = $candidateDirectory
        $originalLocalAppData = $env:LOCALAPPDATA
        try {
            $env:LOCALAPPDATA = $clipboardStateDirectory
            $application = Start-Process -FilePath $fullExecutablePath -ArgumentList "--demo-workspace" -PassThru
        }
        finally {
            $env:LOCALAPPDATA = $originalLocalAppData
        }
    }
    elseif ($FloatingPanelsOnly) {
        $candidateDirectory = Join-Path ([System.IO.Path]::GetTempPath()) `
            ('canexus-floating-panels-' + [Guid]::NewGuid().ToString('N'))
        [void] (New-Item -ItemType Directory -Path $candidateDirectory)
        $floatingStateDirectory = $candidateDirectory
        $originalLocalAppData = $env:LOCALAPPDATA
        try {
            $env:LOCALAPPDATA = $floatingStateDirectory
            $application = Start-Process -FilePath $fullExecutablePath -ArgumentList "--demo-workspace" -PassThru
        }
        finally {
            $env:LOCALAPPDATA = $originalLocalAppData
        }
    }
    else {
        $application = Start-Process -FilePath $fullExecutablePath -ArgumentList "--demo-workspace" -PassThru
    }
    $window = Wait-ForApplicationWindow -Process $application -TimeoutSeconds $TimeoutSeconds

    if ($FloatingPanelsOnly) {
        Invoke-FloatingPanelsOnlyAcceptance -Process $application -TimeoutSeconds $TimeoutSeconds
        return
    }

    if ($Showcase) {
        if ($KeyboardOnly -or $CommandPaletteOnly -or $ClipboardOnly) {
            throw 'The -Showcase and keyboard-only phases cannot run together.'
        }
        $showcaseControls = Wait-ForShowcaseControls -Process $application -TimeoutSeconds $TimeoutSeconds
        foreach ($control in $showcaseControls) {
            Write-Output "Windows showcase UIA: $control"
        }
        Write-Output "Windows component showcase UI Automation passed for PID $($application.Id); no controls were activated or changed."
        return
    }

    if ($KeyboardOnly -or $CommandPaletteOnly) {
        if (-not ('CanexusKeyboardNative' -as [type])) {
            Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class CanexusKeyboardNative {
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] [return: MarshalAs(UnmanagedType.Bool)]
    public static extern bool SetForegroundWindow(IntPtr hWnd);
}
'@
        }
        Add-Type -AssemblyName System.Windows.Forms
        $application.Refresh()
        if ([CanexusKeyboardNative]::GetForegroundWindow() -ne $application.MainWindowHandle -and
            -not [CanexusKeyboardNative]::SetForegroundWindow($application.MainWindowHandle)) {
            throw 'Windows refused to foreground the CANexus Studio test window; no keyboard input was sent.'
        }
        $foregroundDeadline = [DateTime]::UtcNow.AddSeconds(3)
        while ([DateTime]::UtcNow -lt $foregroundDeadline -and
            [CanexusKeyboardNative]::GetForegroundWindow() -ne $application.MainWindowHandle) {
            Start-Sleep -Milliseconds 50
        }
        if ([CanexusKeyboardNative]::GetForegroundWindow() -ne $application.MainWindowHandle) {
            throw 'CANexus Studio did not become the foreground window; no keyboard input was sent.'
        }
        $window = Get-ApplicationWindow -Process $application
        [void] (Wait-ForFocusedElement -Process $application -TimeoutSeconds $TimeoutSeconds)
        if ($KeyboardOnly) {
            [void] (Focus-TargetByTab -Process $application -Name 'Filters' `
                -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds ([Math]::Max($TimeoutSeconds, 90)))
            Send-TargetKey -Process $application -Keys ' '
            [void] (Wait-ForCanIdInput -Process $application -TimeoutSeconds $TimeoutSeconds)
            $selectedSequence = Invoke-KeyboardOnlyAcceptance -Process $application -TimeoutSeconds $TimeoutSeconds
            Write-Output "Windows keyboard-only acceptance passed: Tab and Space started capture, Ctrl+A and key text filtered CAN ID 123, Space selected sequence $selectedSequence, Inspector showed that exact sequence / 0x123, and Tab / Space stopped capture. UI Automation was read-only in this phase."
            return
        }

        Invoke-CommandPaletteOnlyAcceptance -Process $application -TimeoutSeconds $TimeoutSeconds
        Write-Output 'Windows command palette keyboard UIA passed: Ctrl+K focused Type a command, Escape dismissed it and restored Commands (Ctrl+K), and querying Reset workspace panels followed by Enter restored the Inspector pane. All native keys were foreground- and PID-guarded.'
        return
    }

    if ($ClipboardOnly) {
        Invoke-TraceClipboardOnlyAcceptance -Process $application -TimeoutSeconds $TimeoutSeconds
        Write-Output 'Windows Trace clipboard acceptance passed: native Copy actions placed the exact cell and visible-row TSV text on the system clipboard. The harness did not clear or seed clipboard contents.'
        return
    }

    $filterButton = Wait-ForApplicationElement -Process $application -Name 'Filters' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $filterButton -Name 'Filters'
    $canIdResult = Wait-ForCanIdInput -Process $application -TimeoutSeconds $TimeoutSeconds
    $window = $canIdResult.Window
    $canId = $canIdResult.Element
    if (-not $canId.Current.IsEnabled) {
        throw "The CAN ID input is present but disabled."
    }

    # Verify the compact menu and every preference through native UI Automation.
    $currentTheme = 'System'
    foreach ($nextTheme in @('Dark', 'Light', 'System', 'Dark')) {
        $themeMenu = Wait-ForApplicationElement -Process $application -Name "Theme: $currentTheme" -TimeoutSeconds $TimeoutSeconds
        Invoke-WindowElement -Element $themeMenu -Name "Theme: $currentTheme"
        foreach ($themeName in @('System theme', 'Dark theme', 'Light theme')) {
            [void] (Wait-ForApplicationElement -Process $application -Name $themeName -TimeoutSeconds $TimeoutSeconds)
        }
        $choice = Wait-ForApplicationElement -Process $application -Name "$nextTheme theme" -TimeoutSeconds $TimeoutSeconds
        Invoke-WindowElement -Element $choice -Name "$nextTheme theme"
        [void] (Wait-ForApplicationElement -Process $application -Name "Theme: $nextTheme" -TimeoutSeconds $TimeoutSeconds)
        $currentTheme = $nextTheme
    }
    $window = Get-ApplicationWindow -Process $application

    $panels = Wait-ForWindowElement -Window $window -Name 'Workspace panels' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $panels -Name 'Workspace panels'
    [void] (Wait-ForWindowElement -Window $window -Name 'Hide Comparison Trace' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    $hideComparison = Find-WindowElement -Window $window -Name 'Hide Comparison Trace' `
        -ControlType ([System.Windows.Automation.ControlType]::Button)
    if ($null -ne $hideComparison) {
        Invoke-WindowElement -Element $hideComparison -Name 'Hide Comparison Trace'
    }
    [void] (Wait-ForWindowElement -Window (Get-ApplicationWindow -Process $application) `
        -Name 'Show Comparison Trace' -ControlType ([System.Windows.Automation.ControlType]::Button) `
        -TimeoutSeconds $TimeoutSeconds)
    Write-Host 'Windows UIA: verified Comparison Trace is hidden before capture.'
    Disable-TraceFollow -Process $application -TimeoutSeconds $TimeoutSeconds
    $window = Get-ApplicationWindow -Process $application

    $start = Wait-ForWindowElement -Window $window -Name 'Start' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) `
        -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $start -Name 'Start'
    [void] (Wait-ForWindowElement -Window $window -Name 'Capturing' -TimeoutSeconds $TimeoutSeconds)

    $accepted = Wait-ForAcceptedEvents -Process $application -MinimumAccepted 8 -TimeoutSeconds $TimeoutSeconds
    Write-Host ("Windows UI Automation: observed {0} accepted events; freezing the top-pinned view before FD row selection." -f $accepted)
    $freeze = Wait-ForApplicationElement -Process $application -Name 'Freeze view' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $freeze -Name 'Freeze view'
    [void] (Wait-ForApplicationElement -Process $application -Name 'View frozen' `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)

    # Reacquire from the frozen, current window and require the primary Trace's
    # selectable row control; Comparison Trace was hidden before capture.
    $window = Get-ApplicationWindow -Process $application
    $fdRow = Wait-ForWindowElement -Window $window -Name '1' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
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
    if ($null -ne $clipboardStateDirectory -and (Test-Path -LiteralPath $clipboardStateDirectory)) {
        Remove-Item -LiteralPath $clipboardStateDirectory -Recurse -Force -ErrorAction SilentlyContinue
    }
    if ($null -ne $floatingStateDirectory -and (Test-Path -LiteralPath $floatingStateDirectory)) {
        Remove-Item -LiteralPath $floatingStateDirectory -Recurse -Force -ErrorAction SilentlyContinue
    }
}
) {
                        [int] $name
                    }
                }
                catch [System.Windows.Automation.ElementNotAvailableException] {
                }
            }
        )
        # The virtual fixture emits CAN ID 0x123 every fourth sequence.
        if ($sequences.Count -gt 0 -and @($sequences | Where-Object { ($_ % 4) -ne 0 }).Count -eq 0) {
            return $sequences.Count
        }
        Start-Sleep -Milliseconds 100
    }
    throw "The CAN ID filter did not produce visible matching rows within $TimeoutSeconds seconds."
}

function Invoke-KeyboardOnlyAcceptance {
    param(
        [System.Diagnostics.Process] $Process,
        [int] $TimeoutSeconds
    )

    # Keep keyboard traversal in the primary Trace. The separate UIA check
    # verifies both Trace panels; this fixture tests filtered row selection.
    # Hosted UIA round trips can take several seconds each. Two runs timed
    # out at 30 s while Tab still advanced normally through the filter fields
    # before the Sequence header. Keep the 400-transition cap, per-transition
    # focus/ownership assertions and exact target; allow a bounded CI budget
    # for the traversal itself, not a product responsiveness target.
    $navigationTimeout = [Math]::Max($TimeoutSeconds, 90)
    [void] (Focus-TargetByTab -Process $Process -Name 'Workspace panels' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $navigationTimeout)
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Focus-TargetByTab -Process $Process -Name 'Hide Comparison Trace' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $navigationTimeout)
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Wait-ForApplicationElement -Process $Process -Name 'Show Comparison Trace' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys '{ESC}{TAB}'
    [void] (Wait-ForFocusedElement -Process $Process -TimeoutSeconds $TimeoutSeconds)

    [void] (Focus-TargetByTab -Process $Process -Name 'Start' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Wait-ForApplicationElement -Process $Process -Name 'Capturing' `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)

    # Eight accepted frames include fixture sequences 0 and 4 (CAN ID 0x123)
    # while keeping the frozen table and keyboard focus path deterministic.
    $accepted = Wait-ForAcceptedEvents -Process $Process -MinimumAccepted 8 -TimeoutSeconds $TimeoutSeconds
    Write-Host ("Keyboard acceptance: observed {0} accepted events; freezing the view." -f $accepted)
    # Freeze is now inside the Trace pane rather than the top toolbar.
    # Use the same bounded traversal budget as Jump to Live and the filters;
    # activation and capture-continuity checks retain their original deadlines.
    [void] (Focus-TargetByTab -Process $Process -Name 'Freeze view' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $navigationTimeout)
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Wait-ForApplicationElement -Process $Process -Name 'View frozen' `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    # A frozen view is paused: capture keeps accepting events and the view
    # shows an unseen count (REQ-TRACE-023/054).
    $unseen = Wait-ForNameMatch -Process $Process -Pattern '^\d+ new since pause' -TimeoutSeconds $TimeoutSeconds
    [void] (Wait-ForAcceptedEvents -Process $Process -MinimumAccepted ($accepted + 4) -TimeoutSeconds $TimeoutSeconds)
    Write-Host ("Keyboard acceptance: frozen view shows unseen count '{0}' while capture continues." -f $unseen)

    # Reset focus to egui's first interested widget before moving into Trace.
    Send-TargetKey -Process $Process -Keys '{ESC}{TAB}'
    [void] (Wait-ForFocusedElement -Process $Process -TimeoutSeconds $TimeoutSeconds)
    $canIdNavigationTimeout = $navigationTimeout

    # Verify the keyboard context-menu route on the first sortable header, then
    # restore the usual first-widget focus before the mask/Inspector proof.
    $sequenceHeaderName = 'Sequence ' + [char] 0x2191
    [void] (Focus-TargetByTab -Process $Process -Name $sequenceHeaderName `
        -ControlType ([System.Windows.Automation.ControlType]::Button) `
        -TimeoutSeconds $canIdNavigationTimeout)
    # Sort through the keyboard: Space on the focused header toggles the
    # direction, a second Space restores it (same widget, renamed on change).
    $descendingHeaderName = 'Sequence ' + [char] 0x2193
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Wait-ForApplicationElement -Process $Process -Name $descendingHeaderName `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys ' '
    # The Comparison panel (when shown) also has an ascending Sequence header,
    # so require the descending name to be gone before trusting the ascending one.
    Wait-ForWindowElement -Window (Get-ApplicationWindow -Process $Process) -Name $descendingHeaderName `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -Absent -TimeoutSeconds $TimeoutSeconds
    [void] (Wait-ForApplicationElement -Process $Process -Name $sequenceHeaderName `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    Write-Host 'Keyboard acceptance: Space on the Sequence header sorted descending and back.'
    Send-TargetKey -Process $Process -Keys '+{F10}'
    [void] (Wait-ForFocusedNamedElement -Process $Process `
        -ExpectedValue 'Column filter expression' `
        -ControlType ([System.Windows.Automation.ControlType]::Edit) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys '{ESC}'
    [void] (Wait-ForFocusedNamedElement -Process $Process `
        -ExpectedValue $sequenceHeaderName `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys '{ESC}{TAB}'
    [void] (Wait-ForFocusedElement -Process $Process -TimeoutSeconds $TimeoutSeconds)

    [void] (Focus-TargetByTab -Process $Process -Name 'CAN ID' `
        -ControlType ([System.Windows.Automation.ControlType]::Edit) -TimeoutSeconds $canIdNavigationTimeout)
    Send-TargetKey -Process $Process -Keys '^a'
    Send-TargetKey -Process $Process -Keys '120/7F0'
    Send-TargetKey -Process $Process -Keys '{TAB}'
    [void] (Wait-ForMatchingRows -Process $Process -TimeoutSeconds $TimeoutSeconds)

    $selectedRow = Focus-SequenceRowByTab -Process $Process -TimeoutSeconds $TimeoutSeconds
    if (($selectedRow.Sequence % 4) -ne 0) {
        throw "Mask 120/7F0 selected unexpected sequence $($selectedRow.Sequence); expected a 0x123 fixture frame."
    }
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Wait-ForApplicationElement -Process $Process -Name '0x123' `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForInspectorSelection -Process $Process -Sequence $selectedRow.Sequence -TimeoutSeconds $TimeoutSeconds)

    Write-Host ("Keyboard acceptance: Inspector verified selected sequence {0} / 0x123; verifying Jump to Live." -f $selectedRow.Sequence)
    $beforeJump = Wait-ForAcceptedEvents -Process $Process -MinimumAccepted 8 -TimeoutSeconds $TimeoutSeconds
    Send-TargetKey -Process $Process -Keys '{ESC}{TAB}'
    [void] (Wait-ForFocusedElement -Process $Process -TimeoutSeconds $TimeoutSeconds)
    [void] (Focus-TargetByTab -Process $Process -Name 'Jump to Live' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $navigationTimeout)
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Wait-ForApplicationElement -Process $Process -Name 'Freeze view' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForApplicationElement -Process $Process -Name 'Capturing' `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForAcceptedEvents -Process $Process -MinimumAccepted ($beforeJump + 2) -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForMatchingRows -Process $Process -TimeoutSeconds $TimeoutSeconds)
    # Jump to Live resumes following, so the unseen count must be gone.
    Wait-ForNameMatch -Process $Process -Pattern '^(Up to )?\d+ new since pause' -Absent -TimeoutSeconds $TimeoutSeconds
    Write-Host 'Keyboard acceptance: Jump to Live resumed the view without stopping capture.'

    # In pinned egui, Escape clears widget focus and the following Tab with no
    # focus selects the first interested widget. Send both under one guard so
    # keyboard ownership cannot change between these navigation keys.
    Send-TargetKey -Process $Process -Keys '{ESC}{TAB}'
    [void] (Wait-ForFocusedElement -Process $Process -TimeoutSeconds $TimeoutSeconds)
    [void] (Focus-TargetByTab -Process $Process -Name 'Stop' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Wait-ForApplicationElement -Process $Process -Name 'Stopped' `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    return $selectedRow.Sequence
}

function Invoke-CommandPaletteOnlyAcceptance {
    param(
        [System.Diagnostics.Process] $Process,
        [int] $TimeoutSeconds
    )

    $paletteInstructions = 'Search commands - Up/Down to select - Enter to run - Esc to close'

    # Normalize only this process's in-memory workspace, then create a visible
    # state change for the harmless Reset workspace panels command to undo.
    $navigationTimeout = [Math]::Max($TimeoutSeconds, 45)
    [void] (Focus-TargetByTab -Process $Process -Name 'Reset panels' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $navigationTimeout)
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Focus-TargetByTab -Process $Process -Name 'Workspace panels' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $navigationTimeout)
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Focus-TargetByTab -Process $Process -Name 'Hide Inspector' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $navigationTimeout)
    Send-TargetKey -Process $Process -Keys ' '
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window -Name 'Show Inspector' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)

    # Reset navigation to the first toolbar control, as in the passing
    # keyboard-only phase, before seeking the Commands button.
    Send-TargetKey -Process $Process -Keys '{ESC}{TAB}'
    [void] (Wait-ForFocusedElement -Process $Process -TimeoutSeconds $TimeoutSeconds)
    [void] (Focus-TargetByTab -Process $Process -Name 'Commands (Ctrl+K)' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $navigationTimeout)
    Send-TargetKey -Process $Process -Keys '^{k}'
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window `
        -Name $paletteInstructions `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForFocusedNamedElement -Process $Process -ExpectedValue 'Type a command' -Property HelpText `
        -ControlType ([System.Windows.Automation.ControlType]::Edit) -TimeoutSeconds $TimeoutSeconds)

    Send-TargetKey -Process $Process -Keys '{ESC}'
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window `
        -Name $paletteInstructions `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -Absent -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForFocusedNamedElement -Process $Process -ExpectedValue 'Commands (Ctrl+K)' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window -Name 'Show Inspector' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)

    # The query has one matching, harmless layout command. Enter must execute
    # it, close the palette, and restore the default Inspector pane.
    Send-TargetKey -Process $Process -Keys '^{k}'
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window `
        -Name $paletteInstructions `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForFocusedNamedElement -Process $Process -ExpectedValue 'Type a command' -Property HelpText `
        -ControlType ([System.Windows.Automation.ControlType]::Edit) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys 'Reset workspace panels'
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window -Name 'Reset workspace panels' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys '{ENTER}'
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window `
        -Name $paletteInstructions `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -Absent -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForFocusedNamedElement -Process $Process -ExpectedValue 'Commands (Ctrl+K)' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window -Name 'Hide Inspector' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForWindowElement -Window $window -Name 'Show Inspector' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -Absent -TimeoutSeconds $TimeoutSeconds)

    # The compact shell opens configuration through the same command palette.
    [void] (Wait-ForWindowElement -Window $window -Name 'Project file' `
        -ControlType ([System.Windows.Automation.ControlType]::Edit) -Absent -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys '^{k}'
    [void] (Wait-ForFocusedNamedElement -Process $Process -ExpectedValue 'Type a command' -Property HelpText `
        -ControlType ([System.Windows.Automation.ControlType]::Edit) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys 'Project setup'
    Send-TargetKey -Process $Process -Keys '{ENTER}'
    [void] (Wait-ForApplicationElement -Process $Process -Name 'Project file' `
        -ControlType ([System.Windows.Automation.ControlType]::Edit) -TimeoutSeconds $TimeoutSeconds)
    $closeSetup = Wait-ForApplicationElement -Process $Process -Name 'Close setup' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $closeSetup -Name 'Close setup'
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window -Name 'Project file' `
        -ControlType ([System.Windows.Automation.ControlType]::Edit) -Absent -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForFocusedNamedElement -Process $Process -ExpectedValue 'Project setup' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)

    # About must report the installed executable's identity and dismiss via Esc.
    $info = & ($Process.MainModule.FileName) --build-info | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0 -or $info.version -notmatch '^\d+\.\d+\.\d+\.\d+$') {
        throw 'Installed executable did not report a four-part version'
    }
    $versionLabel = "Version: $($info.version)"
    $about = Wait-ForApplicationElement -Process $Process -Name 'About' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $about -Name 'About'
    [void] (Wait-ForApplicationElement -Process $Process -Name $versionLabel `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForApplicationElement -Process $Process -Name "Git commit: $($info.commit)" `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys '{ESC}'
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window -Name $versionLabel `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -Absent -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForFocusedNamedElement -Process $Process -ExpectedValue 'About' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys '^{k}'
    [void] (Wait-ForFocusedNamedElement -Process $Process -ExpectedValue 'Type a command' -Property HelpText `
        -ControlType ([System.Windows.Automation.ControlType]::Edit) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys 'About CANexus Studio'
    Send-TargetKey -Process $Process -Keys '{ENTER}'
    [void] (Wait-ForApplicationElement -Process $Process -Name $versionLabel `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    $closeAbout = Wait-ForApplicationElement -Process $Process -Name 'Close About' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $closeAbout -Name 'Close About'
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window -Name $versionLabel `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -Absent -TimeoutSeconds $TimeoutSeconds)
}

function Invoke-TraceClipboardOnlyAcceptance {
    param(
        [System.Diagnostics.Process] $Process,
        [int] $TimeoutSeconds
    )

    Initialize-ClipboardNativeInput
    Bring-ClipboardWindowToForeground -Process $Process
    $filterButton = Wait-ForApplicationElement -Process $Process -Name 'Filters' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $filterButton -Name 'Filters'
    [void] (Wait-ForCanIdInput -Process $Process -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForFocusedElement -Process $Process -TimeoutSeconds $TimeoutSeconds)

    [void] (Assert-ClipboardWindowForeground -Process $Process)
    $window = Get-ApplicationWindow -Process $Process
    $panels = Wait-ForWindowElement -Window $window -Name 'Workspace panels' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    Invoke-OwnedWindowElement -Process $Process -Element $panels -Name 'Workspace panels'
    [void] (Wait-ForWindowElement -Window $window -Name 'Hide Comparison Trace' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    $hideComparison = Find-WindowElement -Window $window -Name 'Hide Comparison Trace' `
        -ControlType ([System.Windows.Automation.ControlType]::Button)
    if ($null -ne $hideComparison) {
        Invoke-OwnedWindowElement -Process $Process -Element $hideComparison -Name 'Hide Comparison Trace'
        [void] (Wait-ForApplicationElement -Process $Process -Name 'Show Comparison Trace' `
            -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    }

    [void] (Assert-ClipboardWindowForeground -Process $Process)
    Disable-TraceFollow -Process $Process -TimeoutSeconds $TimeoutSeconds
    [void] (Assert-ClipboardWindowForeground -Process $Process)

    # Keep one Trace and its default visible columns so the expected first
    # chronological row is deterministic: Follow stays Off, the scroll viewport
    # remains at the top, and sequence 0 is CAN ID 123 with bytes 12 34.
    # This phase launches with a private empty LOCALAPPDATA root, so startup
    # defaults are deterministic; Follow is explicitly disabled above.

    $start = Wait-ForApplicationElement -Process $Process -Name 'Start' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    Invoke-OwnedWindowElement -Process $Process -Element $start -Name 'Start'
    [void] (Wait-ForApplicationElement -Process $Process -Name 'Capturing' `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForAcceptedEvents -Process $Process -MinimumAccepted 8 -TimeoutSeconds $TimeoutSeconds)
    $stop = Wait-ForApplicationElement -Process $Process -Name 'Stop' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    Invoke-OwnedWindowElement -Process $Process -Element $stop -Name 'Stop'
    [void] (Wait-ForApplicationElement -Process $Process -Name 'Stopped' `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)

    $cell = Find-FirstChronologicalIdCell -Process $Process -TimeoutSeconds $TimeoutSeconds
    $window = Assert-ClipboardWindowForeground -Process $Process
    $previousSequence = [CanexusClipboardNative]::GetClipboardSequenceNumber()
    Write-Host 'Windows clipboard proof: opening first cell-copy menu.'
    Send-TargetRightClick -Process $Process -Element $cell
    $copyCell = Wait-ForWindowElement -Window (Get-ApplicationWindow -Process $Process) `
        -Name 'Copy cell' -ControlType ([System.Windows.Automation.ControlType]::Button) `
        -TimeoutSeconds $TimeoutSeconds
    Write-Host 'Windows clipboard proof: first cell-copy menu appeared.'
    Invoke-OwnedWindowElement -Process $Process -Element $copyCell -Name 'Copy cell'
    [void] (Wait-ForWindowElement -Window (Get-ApplicationWindow -Process $Process) `
        -Name 'Copy cell' -ControlType ([System.Windows.Automation.ControlType]::Button) `
        -Absent -TimeoutSeconds $TimeoutSeconds)
    Wait-ForClipboardTextChange -PreviousSequence $previousSequence -ExpectedText '123' -Phase 'first cell copy' `
        -TimeoutSeconds $TimeoutSeconds

    # Reacquire the live cell after the first popup, then verify the exact
    # visible six-column TSV without changing or clearing any prior clipboard.
    $cell = Find-FirstChronologicalIdCell -Process $Process -TimeoutSeconds $TimeoutSeconds
    $previousSequence = [CanexusClipboardNative]::GetClipboardSequenceNumber()
    Write-Host 'Windows clipboard proof: opening second displayed-row menu.'
    Send-TargetRightClick -Process $Process -Element $cell
    $copyRow = Wait-ForWindowElement -Window (Get-ApplicationWindow -Process $Process) `
        -Name 'Copy displayed row (TSV)' -ControlType ([System.Windows.Automation.ControlType]::Button) `
        -TimeoutSeconds $TimeoutSeconds
    Write-Host 'Windows clipboard proof: second displayed-row menu appeared.'
    Invoke-OwnedWindowElement -Process $Process -Element $copyRow -Name 'Copy displayed row (TSV)'
    [void] (Wait-ForWindowElement -Window (Get-ApplicationWindow -Process $Process) `
        -Name 'Copy displayed row (TSV)' -ControlType ([System.Windows.Automation.ControlType]::Button) `
        -Absent -TimeoutSeconds $TimeoutSeconds)
    $expectedRow = "0`t0.000`tCAN 1`t123`tClassic`t12 34"
    Wait-ForClipboardTextChange -PreviousSequence $previousSequence -ExpectedText $expectedRow -Phase 'displayed row copy' `
        -TimeoutSeconds $TimeoutSeconds
}

try {
    if ($ClipboardOnly) {
        $candidateDirectory = Join-Path ([System.IO.Path]::GetTempPath()) `
            ('canexus-clipboard-' + [Guid]::NewGuid().ToString('N'))
        [void] (New-Item -ItemType Directory -Path $candidateDirectory)
        $clipboardStateDirectory = $candidateDirectory
        $originalLocalAppData = $env:LOCALAPPDATA
        try {
            $env:LOCALAPPDATA = $clipboardStateDirectory
            $application = Start-Process -FilePath $fullExecutablePath -ArgumentList "--demo-workspace" -PassThru
        }
        finally {
            $env:LOCALAPPDATA = $originalLocalAppData
        }
    }
    elseif ($FloatingPanelsOnly) {
        $candidateDirectory = Join-Path ([System.IO.Path]::GetTempPath()) `
            ('canexus-floating-panels-' + [Guid]::NewGuid().ToString('N'))
        [void] (New-Item -ItemType Directory -Path $candidateDirectory)
        $floatingStateDirectory = $candidateDirectory
        $originalLocalAppData = $env:LOCALAPPDATA
        try {
            $env:LOCALAPPDATA = $floatingStateDirectory
            $application = Start-Process -FilePath $fullExecutablePath -ArgumentList "--demo-workspace" -PassThru
        }
        finally {
            $env:LOCALAPPDATA = $originalLocalAppData
        }
    }
    else {
        $application = Start-Process -FilePath $fullExecutablePath -ArgumentList "--demo-workspace" -PassThru
    }
    $window = Wait-ForApplicationWindow -Process $application -TimeoutSeconds $TimeoutSeconds

    if ($FloatingPanelsOnly) {
        Invoke-FloatingPanelsOnlyAcceptance -Process $application -TimeoutSeconds $TimeoutSeconds
        return
    }

    if ($Showcase) {
        if ($KeyboardOnly -or $CommandPaletteOnly -or $ClipboardOnly) {
            throw 'The -Showcase and keyboard-only phases cannot run together.'
        }
        $showcaseControls = Wait-ForShowcaseControls -Process $application -TimeoutSeconds $TimeoutSeconds
        foreach ($control in $showcaseControls) {
            Write-Output "Windows showcase UIA: $control"
        }
        Write-Output "Windows component showcase UI Automation passed for PID $($application.Id); no controls were activated or changed."
        return
    }

    if ($KeyboardOnly -or $CommandPaletteOnly) {
        if (-not ('CanexusKeyboardNative' -as [type])) {
            Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class CanexusKeyboardNative {
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] [return: MarshalAs(UnmanagedType.Bool)]
    public static extern bool SetForegroundWindow(IntPtr hWnd);
}
'@
        }
        Add-Type -AssemblyName System.Windows.Forms
        $application.Refresh()
        if ([CanexusKeyboardNative]::GetForegroundWindow() -ne $application.MainWindowHandle -and
            -not [CanexusKeyboardNative]::SetForegroundWindow($application.MainWindowHandle)) {
            throw 'Windows refused to foreground the CANexus Studio test window; no keyboard input was sent.'
        }
        $foregroundDeadline = [DateTime]::UtcNow.AddSeconds(3)
        while ([DateTime]::UtcNow -lt $foregroundDeadline -and
            [CanexusKeyboardNative]::GetForegroundWindow() -ne $application.MainWindowHandle) {
            Start-Sleep -Milliseconds 50
        }
        if ([CanexusKeyboardNative]::GetForegroundWindow() -ne $application.MainWindowHandle) {
            throw 'CANexus Studio did not become the foreground window; no keyboard input was sent.'
        }
        $window = Get-ApplicationWindow -Process $application
        [void] (Wait-ForFocusedElement -Process $application -TimeoutSeconds $TimeoutSeconds)
        if ($KeyboardOnly) {
            [void] (Focus-TargetByTab -Process $application -Name 'Filters' `
                -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds ([Math]::Max($TimeoutSeconds, 90)))
            Send-TargetKey -Process $application -Keys ' '
            [void] (Wait-ForCanIdInput -Process $application -TimeoutSeconds $TimeoutSeconds)
            $selectedSequence = Invoke-KeyboardOnlyAcceptance -Process $application -TimeoutSeconds $TimeoutSeconds
            Write-Output "Windows keyboard-only acceptance passed: Tab and Space started capture, Ctrl+A and key text filtered CAN ID 123, Space selected sequence $selectedSequence, Inspector showed that exact sequence / 0x123, and Tab / Space stopped capture. UI Automation was read-only in this phase."
            return
        }

        Invoke-CommandPaletteOnlyAcceptance -Process $application -TimeoutSeconds $TimeoutSeconds
        Write-Output 'Windows command palette keyboard UIA passed: Ctrl+K focused Type a command, Escape dismissed it and restored Commands (Ctrl+K), and querying Reset workspace panels followed by Enter restored the Inspector pane. All native keys were foreground- and PID-guarded.'
        return
    }

    if ($ClipboardOnly) {
        Invoke-TraceClipboardOnlyAcceptance -Process $application -TimeoutSeconds $TimeoutSeconds
        Write-Output 'Windows Trace clipboard acceptance passed: native Copy actions placed the exact cell and visible-row TSV text on the system clipboard. The harness did not clear or seed clipboard contents.'
        return
    }

    $filterButton = Wait-ForApplicationElement -Process $application -Name 'Filters' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $filterButton -Name 'Filters'
    $canIdResult = Wait-ForCanIdInput -Process $application -TimeoutSeconds $TimeoutSeconds
    $window = $canIdResult.Window
    $canId = $canIdResult.Element
    if (-not $canId.Current.IsEnabled) {
        throw "The CAN ID input is present but disabled."
    }

    # Verify the compact menu and every preference through native UI Automation.
    $currentTheme = 'System'
    foreach ($nextTheme in @('Dark', 'Light', 'System', 'Dark')) {
        $themeMenu = Wait-ForApplicationElement -Process $application -Name "Theme: $currentTheme" -TimeoutSeconds $TimeoutSeconds
        Invoke-WindowElement -Element $themeMenu -Name "Theme: $currentTheme"
        foreach ($themeName in @('System theme', 'Dark theme', 'Light theme')) {
            [void] (Wait-ForApplicationElement -Process $application -Name $themeName -TimeoutSeconds $TimeoutSeconds)
        }
        $choice = Wait-ForApplicationElement -Process $application -Name "$nextTheme theme" -TimeoutSeconds $TimeoutSeconds
        Invoke-WindowElement -Element $choice -Name "$nextTheme theme"
        [void] (Wait-ForApplicationElement -Process $application -Name "Theme: $nextTheme" -TimeoutSeconds $TimeoutSeconds)
        $currentTheme = $nextTheme
    }
    $window = Get-ApplicationWindow -Process $application

    $panels = Wait-ForWindowElement -Window $window -Name 'Workspace panels' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $panels -Name 'Workspace panels'
    [void] (Wait-ForWindowElement -Window $window -Name 'Hide Comparison Trace' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    $hideComparison = Find-WindowElement -Window $window -Name 'Hide Comparison Trace' `
        -ControlType ([System.Windows.Automation.ControlType]::Button)
    if ($null -ne $hideComparison) {
        Invoke-WindowElement -Element $hideComparison -Name 'Hide Comparison Trace'
    }
    [void] (Wait-ForWindowElement -Window (Get-ApplicationWindow -Process $application) `
        -Name 'Show Comparison Trace' -ControlType ([System.Windows.Automation.ControlType]::Button) `
        -TimeoutSeconds $TimeoutSeconds)
    Write-Host 'Windows UIA: verified Comparison Trace is hidden before capture.'
    Disable-TraceFollow -Process $application -TimeoutSeconds $TimeoutSeconds
    $window = Get-ApplicationWindow -Process $application

    $start = Wait-ForWindowElement -Window $window -Name 'Start' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) `
        -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $start -Name 'Start'
    [void] (Wait-ForWindowElement -Window $window -Name 'Capturing' -TimeoutSeconds $TimeoutSeconds)

    $accepted = Wait-ForAcceptedEvents -Process $application -MinimumAccepted 8 -TimeoutSeconds $TimeoutSeconds
    Write-Host ("Windows UI Automation: observed {0} accepted events; freezing the top-pinned view before FD row selection." -f $accepted)
    $freeze = Wait-ForApplicationElement -Process $application -Name 'Freeze view' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
    Invoke-WindowElement -Element $freeze -Name 'Freeze view'
    [void] (Wait-ForApplicationElement -Process $application -Name 'View frozen' `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)

    # Reacquire from the frozen, current window and require the primary Trace's
    # selectable row control; Comparison Trace was hidden before capture.
    $window = Get-ApplicationWindow -Process $application
    $fdRow = Wait-ForWindowElement -Window $window -Name '1' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds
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
    if ($null -ne $clipboardStateDirectory -and (Test-Path -LiteralPath $clipboardStateDirectory)) {
        Remove-Item -LiteralPath $clipboardStateDirectory -Recurse -Force -ErrorAction SilentlyContinue
    }
    if ($null -ne $floatingStateDirectory -and (Test-Path -LiteralPath $floatingStateDirectory)) {
        Remove-Item -LiteralPath $floatingStateDirectory -Recurse -Force -ErrorAction SilentlyContinue
    }
}
