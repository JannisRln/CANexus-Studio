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
            $element = Find-WindowElement -Window $window -Name $Name -ControlType $ControlType
            if ($null -ne $element) {
                return $element
            }
        }
        Start-Sleep -Milliseconds 100
    }
    throw "Timed out after $TimeoutSeconds seconds waiting for '$Name' in CANexus Studio."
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
            if ($Name -ceq 'CAN ID') {
                Write-Host ("Keyboard acceptance: Tab reached CAN ID after {0} focus transitions." -f $index)
            }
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
    throw "Keyboard Tab did not reach '$Name' within $TimeoutSeconds seconds or $limit focus changes. Recent UIA focus: $($recentFocus -join ' -> ')"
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
        foreach ($element in (Get-RawWindowDescendants -Window $window)) {
            try {
                if ($element.Current.Name -match '^Matching rows: ([1-9]\d*)$') {
                    return [int] $Matches[1]
                }
            }
            catch [System.Windows.Automation.ElementNotAvailableException] {
            }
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

    [void] (Focus-TargetByTab -Process $Process -Name 'Start' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Wait-ForApplicationElement -Process $Process -Name 'Capturing' `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)

    # Eight accepted frames include fixture sequences 0 and 4 (CAN ID 0x123)
    # while keeping the frozen table and keyboard focus path deterministic.
    $accepted = Wait-ForAcceptedEvents -Process $Process -MinimumAccepted 8 -TimeoutSeconds $TimeoutSeconds
    Write-Host ("Keyboard acceptance: observed {0} accepted events; freezing the view." -f $accepted)
    [void] (Focus-TargetByTab -Process $Process -Name 'Freeze view' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Wait-ForApplicationElement -Process $Process -Name 'View frozen' `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)

    # Reset focus to egui's first interested widget before moving into Trace.
    Send-TargetKey -Process $Process -Keys '{ESC}{TAB}'
    [void] (Wait-ForFocusedElement -Process $Process -TimeoutSeconds $TimeoutSeconds)
    $canIdNavigationTimeout = [Math]::Max($TimeoutSeconds, 30)
    [void] (Focus-TargetByTab -Process $Process -Name 'CAN ID' `
        -ControlType ([System.Windows.Automation.ControlType]::Edit) -TimeoutSeconds $canIdNavigationTimeout)
    Send-TargetKey -Process $Process -Keys '^a'
    Send-TargetKey -Process $Process -Keys '123'
    Send-TargetKey -Process $Process -Keys '{TAB}'
    [void] (Wait-ForMatchingRows -Process $Process -TimeoutSeconds $TimeoutSeconds)

    $selectedRow = Focus-SequenceRowByTab -Process $Process -TimeoutSeconds $TimeoutSeconds
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Wait-ForApplicationElement -Process $Process -Name '0x123' `
        -ControlType ([System.Windows.Automation.ControlType]::Text) -TimeoutSeconds $TimeoutSeconds)
    [void] (Wait-ForInspectorSelection -Process $Process -Sequence $selectedRow.Sequence -TimeoutSeconds $TimeoutSeconds)

    Write-Host ("Keyboard acceptance: Inspector verified selected sequence {0} / 0x123; resetting widget focus before Tab navigation to Stop." -f $selectedRow.Sequence)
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

    $paletteInstructions = 'Search commands ' + [char]0x00B7 + ' ' + [char]0x2191 + '/' + [char]0x2193 + ' to select ' + [char]0x00B7 + ' Enter to run ' + [char]0x00B7 + ' Esc to close'

    # Normalize only this process's in-memory workspace, then create a visible
    # state change for the harmless Reset workspace panels command to undo.
    $navigationTimeout = [Math]::Max($TimeoutSeconds, 30)
    [void] (Focus-TargetByTab -Process $Process -Name 'Reset panels' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $navigationTimeout)
    Send-TargetKey -Process $Process -Keys ' '
    [void] (Focus-TargetByTab -Process $Process -Name 'Hide Inspector' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $navigationTimeout)
    Send-TargetKey -Process $Process -Keys ' '
    $window = Get-ApplicationWindow -Process $Process
    [void] (Wait-ForWindowElement -Window $window -Name 'Show Inspector' `
        -ControlType ([System.Windows.Automation.ControlType]::Button) -TimeoutSeconds $TimeoutSeconds)

    # Reach the shortcut button with real, PID-guarded Tab input so the app's
    # own focus manager records the same widget that UIA reports as focused.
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
}

try {
    $application = Start-Process -FilePath $fullExecutablePath -PassThru
    $window = Wait-ForApplicationWindow -Process $application -TimeoutSeconds $TimeoutSeconds

    if ($Showcase) {
        if ($KeyboardOnly -or $CommandPaletteOnly) {
            throw 'The -Showcase and keyboard-only phases cannot run together.'
        }
        $showcaseControls = Wait-ForShowcaseControls -Process $application -TimeoutSeconds $TimeoutSeconds
        foreach ($control in $showcaseControls) {
            Write-Output "Windows showcase UIA: $control"
        }
        Write-Output "Windows component showcase UI Automation passed for PID $($application.Id); no controls were activated or changed."
        return
    }

    if ($KeyboardOnly) {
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
        $canIdResult = Wait-ForCanIdInput -Process $application -TimeoutSeconds $TimeoutSeconds
        $window = $canIdResult.Window
        [void] (Wait-ForFocusedElement -Process $application -TimeoutSeconds $TimeoutSeconds)
        $selectedSequence = Invoke-KeyboardOnlyAcceptance -Process $application -TimeoutSeconds $TimeoutSeconds
        Write-Output "Windows keyboard-only acceptance passed: Tab and Space started capture, Ctrl+A and key text filtered CAN ID 123, Space selected sequence $selectedSequence, Inspector showed that exact sequence / 0x123, and Tab / Space stopped capture. UI Automation was read-only in this phase."
        return
    }

    if ($CommandPaletteOnly) {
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
        [void] (Wait-ForCanIdInput -Process $application -TimeoutSeconds $TimeoutSeconds)
        [void] (Wait-ForFocusedElement -Process $application -TimeoutSeconds $TimeoutSeconds)
        Invoke-CommandPaletteOnlyAcceptance -Process $application -TimeoutSeconds $TimeoutSeconds
        Write-Output 'Windows command palette keyboard UIA passed: Ctrl+K focused Type a command, Escape dismissed it and restored Commands (Ctrl+K), and querying Reset workspace panels followed by Enter restored the Inspector pane. All native keys were foreground- and PID-guarded.'
        return
    }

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
