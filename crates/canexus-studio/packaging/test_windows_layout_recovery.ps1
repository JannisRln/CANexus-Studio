<#
.SYNOPSIS
    Native Windows UIA acceptance for recoverable workspace layout failures.
.DESCRIPTION
    Runs the release executable in isolated machine-local state. Tests invalid
    JSON, an unsupported schema version, an unavailable panel identity and
    a native floating window saved on a now-absent monitor.
    Capture uses only the default virtual source. No installed user state is used.
#>
param(
    [Parameter(Mandatory = $true, Position = 0)]
    [string] $ExecutablePath,

    [ValidateRange(2, 60)]
    [int] $TimeoutSeconds = 15
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$exe = (Resolve-Path -LiteralPath $ExecutablePath).Path
if (-not (Test-Path -LiteralPath $exe -PathType Leaf) -or
    [IO.Path]::GetExtension($exe) -ine '.exe') {
    throw "Expected a Windows executable: $exe"
}

Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
Add-Type -AssemblyName WindowsBase


# Enumerate process-owned HWNDs by exact title instead of MainWindowHandle,
# which may change when a native floating viewport receives focus.
Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
public static class CanexusRecoveryWindows {
    private delegate bool EnumProc(IntPtr hwnd, IntPtr state);
    [DllImport("user32.dll")] private static extern bool EnumWindows(EnumProc callback, IntPtr state);
    [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("user32.dll")] private static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern bool IsWindow(IntPtr hwnd);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern int GetWindowText(IntPtr hwnd, StringBuilder text, int count);
    [DllImport("user32.dll")] private static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    [DllImport("user32.dll")] private static extern bool GetClientRect(IntPtr hwnd, out RECT rect);
    [DllImport("user32.dll")] private static extern bool ClientToScreen(IntPtr hwnd, ref POINT point);
    [DllImport("user32.dll")] private static extern uint GetDpiForWindow(IntPtr hwnd);
    [DllImport("user32.dll")] private static extern IntPtr MonitorFromWindow(IntPtr hwnd, uint flags);
    [DllImport("user32.dll")] private static extern bool GetMonitorInfo(IntPtr monitor, ref MONITORINFO info);
    [StructLayout(LayoutKind.Sequential)] private struct POINT { public int X, Y; }
    [StructLayout(LayoutKind.Sequential)] private struct RECT { public int Left, Top, Right, Bottom; }
    [StructLayout(LayoutKind.Sequential)] private struct MONITORINFO {
        public uint Size;
        public RECT Monitor, Work;
        public uint Flags;
    }
    public static IntPtr[] Named(uint expectedPid, string title) {
        var handles = new List<IntPtr>();
        EnumProc callback = delegate(IntPtr hwnd, IntPtr state) {
            uint pid;
            GetWindowThreadProcessId(hwnd, out pid);
            if (pid == expectedPid && IsWindowVisible(hwnd)) {
                var text = new StringBuilder(256);
                GetWindowText(hwnd, text, text.Capacity);
                if (String.Equals(text.ToString(), title, StringComparison.Ordinal)) handles.Add(hwnd);
            }
            return true;
        };
        EnumWindows(callback, IntPtr.Zero);
        GC.KeepAlive(callback);
        return handles.ToArray();
    }
    // Use physical coordinates on the calling thread, including negative
    // monitor origins. Require a reachable title strip, not a fully visible
    // outer frame (Windows adds invisible resize borders).
    public static bool HasReachableTitle(IntPtr hwnd) {
        IntPtr previous = SetThreadDpiAwarenessContext(new IntPtr(-4));
        if (previous == IntPtr.Zero) throw new InvalidOperationException("Cannot enter per-monitor DPI context.");
        try {
            RECT rect;
            if (!GetClientRect(hwnd, out rect)) return false;
            var origin = new POINT();
            if (!ClientToScreen(hwnd, ref origin)) return false;
            uint dpi = GetDpiForWindow(hwnd);
            if (dpi == 0) return false;
            int barHeight = (int)Math.Ceiling(18.0 * dpi / 96.0);
            int minWidth = (int)Math.Ceiling(40.0 * dpi / 96.0);
            IntPtr monitor = MonitorFromWindow(hwnd, 0);
            if (monitor == IntPtr.Zero) return false;
            var info = new MONITORINFO();
            info.Size = (uint)Marshal.SizeOf(typeof(MONITORINFO));
            if (!GetMonitorInfo(monitor, ref info)) return false;
            int width = Math.Min(origin.X + rect.Right, info.Work.Right) - Math.Max(origin.X, info.Work.Left);
            int height = Math.Min(origin.Y + barHeight, info.Work.Bottom) - Math.Max(origin.Y, info.Work.Top);
            return rect.Right > 0 && rect.Bottom >= barHeight && width >= minWidth && height >= barHeight / 2;
        } finally {
            SetThreadDpiAwarenessContext(previous);
        }
    }
}
'@

function Wait-NativeWindow {
    param([Diagnostics.Process] $App, [string] $Title, [switch] $Reachable)
    $clock = [Diagnostics.Stopwatch]::StartNew()
    while ($clock.Elapsed.TotalSeconds -lt $TimeoutSeconds) {
        $App.Refresh()
        if ($App.HasExited) { throw "PID $($App.Id) exited while waiting for '$Title'." }
        $handles = @([CanexusRecoveryWindows]::Named([uint32] $App.Id, $Title))
        if ($handles.Count -eq 1 -and
            (-not $Reachable -or [CanexusRecoveryWindows]::HasReachableTitle($handles[0]))) {
            return $handles[0]
        }
        Start-Sleep -Milliseconds 100
    }
    throw "No unique reachable native '$Title' window for PID $($App.Id)."
}

function Wait-NativeWindowClosed {
    param([Diagnostics.Process] $App, [IntPtr] $Handle)
    $clock = [Diagnostics.Stopwatch]::StartNew()
    while ($clock.Elapsed.TotalSeconds -lt $TimeoutSeconds) {
        $App.Refresh()
        if ($App.HasExited) { throw 'Application exited during redock.' }
        if (-not [CanexusRecoveryWindows]::IsWindow($Handle)) { return }
        Start-Sleep -Milliseconds 100
    }
    throw "Native window $Handle did not close during redock."
}

function Get-OwnedElements {
    param([Diagnostics.Process] $App)

    $App.Refresh()
    if ($App.HasExited) {
        throw "Application PID $($App.Id) exited unexpectedly: $($App.ExitCode)"
    }
    $roots = @([CanexusRecoveryWindows]::Named([uint32] $App.Id, 'CANexus Studio'))
    if ($roots.Count -ne 1) { return }

    $window = [System.Windows.Automation.AutomationElement]::FromHandle($roots[0])
    if ($window.Current.ProcessId -ne $App.Id) {
        throw 'Main HWND does not belong to the launched application.'
    }
    $owner = [System.Windows.Automation.PropertyCondition]::new(
        [System.Windows.Automation.AutomationElement]::ProcessIdProperty, $App.Id
    )
    foreach ($element in $window.FindAll([System.Windows.Automation.TreeScope]::Descendants, $owner)) {
        $element
    }
}

function Wait-Ui {
    param(
        [Diagnostics.Process] $App,
        [string] $NamePattern,
        [System.Windows.Automation.ControlType] $ControlType,
        [int] $MinimumAccepted = -1
    )

    $clock = [Diagnostics.Stopwatch]::StartNew()
    $observed = @()
    while ($clock.Elapsed.TotalSeconds -lt $TimeoutSeconds) {
        try {
            $observed = @()
            foreach ($element in @(Get-OwnedElements $App)) {
                $current = $element.Current
                if ($observed.Count -lt 30 -and $current.Name) {
                    $observed += $current.Name
                }
                if ($null -ne $ControlType -and $current.ControlType -ne $ControlType) {
                    continue
                }
                if ($current.Name -cnotmatch $NamePattern -or $current.IsOffscreen) {
                    continue
                }
                if ($MinimumAccepted -ge 0 -and
                    [long]([regex]::Match($current.Name, '^Accepted (\d+)').Groups[1].Value) -lt $MinimumAccepted) {
                    continue
                }
                return $element
            }
        }
        catch [System.Windows.Automation.ElementNotAvailableException] {
            # AccessKit can replace the tree between queries; reacquire the HWND.
        }
        Start-Sleep -Milliseconds 100
    }
    throw "PID $($App.Id): UIA timeout for '$NamePattern'; observed: $($observed -join '; ')"
}

function Invoke-Button {
    param([Diagnostics.Process] $App, [string] $Name)

    $button = Wait-Ui $App ('^' + [regex]::Escape($Name) + '$') ([System.Windows.Automation.ControlType]::Button)
    if (-not $button.Current.IsEnabled -or $button.Current.ProcessId -ne $App.Id) {
        throw "Button '$Name' is disabled or not owned by the test application."
    }
    $pattern = $null
    if (-not $button.TryGetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern, [ref] $pattern)) {
        throw "Button '$Name' does not expose the UIA Invoke pattern."
    }
    ([System.Windows.Automation.InvokePattern] $pattern).Invoke()
}

function Wait-Text {
    param([Diagnostics.Process] $App, [string] $Pattern)
    [void] (Wait-Ui $App $Pattern ([System.Windows.Automation.ControlType]::Text))
}

function Assert-DefaultWorkspace {
    param([Diagnostics.Process] $App)
    [void] (Wait-Ui $App '^Trace$')
    [void] (Wait-Ui $App '^Inspector$')
}

function Assert-FileBytes {
    param([string] $Path, [string] $Expected, [string] $Phase)
    $actual = [Convert]::ToBase64String([IO.File]::ReadAllBytes($Path))
    if ($actual -cne $Expected) {
        throw "$Phase modified the layout without explicit Save layout."
    }
}

function Start-IsolatedApp {
    param([string] $LocalState)
    # Start-Process inherits a private LOCALAPPDATA, which the app's documented
    # state_dir uses. Restore the parent environment immediately after launch.
    $previous = $env:LOCALAPPDATA
    try {
        $env:LOCALAPPDATA = $LocalState
        Start-Process -FilePath $exe -PassThru
    }
    finally {
        $env:LOCALAPPDATA = $previous
    }
}

function Close-TestApp {
    param([Diagnostics.Process] $App)
    if ($null -eq $App) { return }
    try {
        if (-not $App.HasExited) {
            [void] $App.CloseMainWindow()
            if (-not $App.WaitForExit(5000)) {
                $App.Kill()
                [void] $App.WaitForExit(5000)
                throw "PID $($App.Id) did not close normally."
            }
        }
        if ($App.ExitCode -ne 0) {
            throw "PID $($App.Id) exited with code $($App.ExitCode)."
        }
    }
    finally {
        $App.Dispose()
    }
}

function Stop-TestApp {
    param([Diagnostics.Process] $App)
    if ($null -eq $App) { return }
    try {
        if (-not $App.HasExited) {
            $App.Kill()
            if (-not $App.WaitForExit(5000)) {
                throw "Could not terminate PID $($App.Id)."
            }
        }
    }
    finally {
        $App.Dispose()
    }
}

$fixtures = [ordered] @{
    malformed = '{invalid JSON'
    future_version = '{"version":999,"root":null}'
    unavailable_panel = '{"version":1,"root":{"kind":"tabs","panels":["missing_panel"],"active":"missing_panel"}}'
}
$root = Join-Path ([IO.Path]::GetTempPath()) ('canexus-layout-recovery-' + [Guid]::NewGuid().ToString('N'))
$utf8 = [Text.UTF8Encoding]::new($false)
[void] (New-Item -ItemType Directory -Path $root)

try {
    foreach ($case in $fixtures.GetEnumerator()) {
        $localState = Join-Path $root $case.Key
        $state = Join-Path $localState 'CANexus Studio'
        [void] (New-Item -ItemType Directory -Path $state -Force)
        $layout = Join-Path $state 'workspace-layout.json'
        [IO.File]::WriteAllText($layout, $case.Value, $utf8)
        $original = [Convert]::ToBase64String([IO.File]::ReadAllBytes($layout))

        $app = $null
        try {
            $app = Start-IsolatedApp $localState
            Wait-Text $app '^Unable to load saved layout:'
            Assert-DefaultWorkspace $app
            Wait-Text $app '^Stopped$'
            Assert-FileBytes $layout $original 'Startup fallback'

            Invoke-Button $app 'Start'
            Wait-Text $app '^Capturing$'
            $counterPattern = '^Accepted (\d+)\s+RAM rejected'
            $counter = Wait-Ui $app $counterPattern ([System.Windows.Automation.ControlType]::Text) -MinimumAccepted 8
            $before = [int] ([regex]::Match($counter.Current.Name, $counterPattern).Groups[1].Value)

            # A failed restore during capture must not replace the live workspace
            # or stop the independent capture session.
            Invoke-Button $app 'Restore layout'
            Wait-Text $app '^Unable to restore layout:'
            Assert-DefaultWorkspace $app
            Wait-Text $app '^Capturing$'
            $afterRestore = Wait-Ui $app $counterPattern ([System.Windows.Automation.ControlType]::Text) -MinimumAccepted $before
            $after = [int] ([regex]::Match($afterRestore.Current.Name, $counterPattern).Groups[1].Value)
            [void] (Wait-Ui $app $counterPattern ([System.Windows.Automation.ControlType]::Text) -MinimumAccepted ($after + 2))
            Assert-FileBytes $layout $original 'Failed restore'

            Invoke-Button $app 'Stop'
            Wait-Text $app '^Stopped$'
            Assert-FileBytes $layout $original 'Capture stop'

            # Explicit save is the only action allowed to replace the fixture.
            Invoke-Button $app 'Save layout'
            Wait-Text $app '^Layout saved$'
            $saved = [Convert]::ToBase64String([IO.File]::ReadAllBytes($layout))
            if ($saved -ceq $original) {
                throw 'Explicit save did not replace the invalid layout.'
            }
            $document = [IO.File]::ReadAllText($layout) | ConvertFrom-Json
            if ($document.version -ne 1 -or $null -eq $document.root) {
                throw 'Expected a current docked workspace (version 1, non-empty root).'
            }
            $closing = $app
            $app = $null
            Close-TestApp $closing
            Assert-FileBytes $layout $saved 'Clean application exit'

            $app = Start-IsolatedApp $localState
            Wait-Text $app '^Stopped$'
            Assert-DefaultWorkspace $app
            foreach ($element in @(Get-OwnedElements $app)) {
                if ($element.Current.Name -cmatch '^Unable to load saved layout:') {
                    throw 'Restart reported a load failure for the recovered layout.'
                }
            }
            Invoke-Button $app 'Restore layout'
            Wait-Text $app '^Layout restored$'
            Assert-DefaultWorkspace $app
            $closing = $app
            $app = $null
            Close-TestApp $closing
            Assert-FileBytes $layout $saved 'Restart and successful restore'
            Write-Output "PASS $($case.Key): fallback, non-destructive failure, continued capture, explicit repair, restart."
        }
        finally {
            Stop-TestApp $app
        }
    }

    # A missing saved display is simulated with a valid v2 layout. This is
    # native HWND acceptance, not a physical hotplug or mixed-DPI test.
    $localState = Join-Path $root 'missing_monitor'
    $state = Join-Path $localState 'CANexus Studio'
    [void] (New-Item -ItemType Directory -Path $state -Force)
    $layout = Join-Path $state 'workspace-layout.json'
    $fixture = @'
{"version":2,"root":{"kind":"tabs","panels":["trace"],"active":"trace"},"floating":[{"id":72831,"root":{"kind":"tabs","panels":["inspector"],"active":"inspector"},"rect":[80,80,480,360],"native":[90080,100,480,360],"monitor":{"name":"removed-display","rect":[90000,0,1920,1080],"scale":1.0}}]}
'@
    [IO.File]::WriteAllText($layout, $fixture, $utf8)
    $original = [Convert]::ToBase64String([IO.File]::ReadAllBytes($layout))
    $app = $null
    try {
        $app = Start-IsolatedApp $localState
        [void] (Wait-NativeWindow $app 'CANexus Studio')
        $child = Wait-NativeWindow $app 'Inspector' -Reachable
        [void] (Wait-Ui $app '^Trace$')
        Wait-Text $app '^Stopped$'

        Assert-FileBytes $layout $original 'Missing monitor startup'

        Invoke-Button $app 'Start'
        Wait-Text $app '^Capturing$'

        $counterPattern = '^Accepted (\d+)\s+RAM rejected'
        $counter = Wait-Ui $app $counterPattern ([System.Windows.Automation.ControlType]::Text) -MinimumAccepted 8
        $before = [long] ([regex]::Match($counter.Current.Name, $counterPattern).Groups[1].Value)
        Invoke-Button $app 'Save layout'
        Wait-Text $app '^Layout saved$'

        $saved = [IO.File]::ReadAllText($layout) | ConvertFrom-Json
        if ($saved.version -ne 2 -or @($saved.floating).Count -ne 1) {
            throw 'Expected a single persisted native floating window.'
        }
        $floating = $saved.floating[0]
        if ($floating.id -ne 72831 -or @($floating.root.panels).Count -ne 1 -or
            $floating.root.panels[0] -cne 'inspector' -or
            $floating.monitor.name -ceq 'removed-display' -or
            $floating.native[0] -ge 90000) {
            throw 'Recovery did not persist the connected monitor and original panel identity.'
        }
        Invoke-Button $app 'Dock floating panels'
        Wait-NativeWindowClosed $app $child
        Assert-DefaultWorkspace $app
        Wait-Text $app '^Capturing$'

        [void] (Wait-Ui $app $counterPattern ([System.Windows.Automation.ControlType]::Text) -MinimumAccepted ($before + 2))
        Invoke-Button $app 'Stop'
        Wait-Text $app '^Stopped$'


        # The saved native window must also be reachable after a fresh process.
        $savedBytes = [Convert]::ToBase64String([IO.File]::ReadAllBytes($layout))
        $closing = $app
        $app = $null
        Close-TestApp $closing
        Assert-FileBytes $layout $savedBytes 'Exit after redock'
        $app = Start-IsolatedApp $localState
        $child = Wait-NativeWindow $app 'Inspector' -Reachable
        Invoke-Button $app 'Dock floating panels'
        Wait-NativeWindowClosed $app $child
        Assert-DefaultWorkspace $app
        $closing = $app
        $app = $null
        Close-TestApp $closing
        Assert-FileBytes $layout $savedBytes 'Restart after monitor recovery'
        Write-Output 'PASS missing_monitor: reachable HWND, saved identity, capture continuity, redock, restart.'
    }
    finally {
        Stop-TestApp $app
    }

}
finally {
    Remove-Item -LiteralPath $root -Recurse -Force
}
)
        Wait-Text $app '^Stopped$'

        Assert-FileBytes $layout $original 'Missing monitor startup'

        Invoke-Button $app 'Start'
        Wait-Text $app '^Capturing$'

        $counterPattern = '^Accepted (\d+)\s+RAM rejected'
        $counter = Wait-Ui $app $counterPattern ([System.Windows.Automation.ControlType]::Text) -MinimumAccepted 8
        $before = [long] ([regex]::Match($counter.Current.Name, $counterPattern).Groups[1].Value)
        Invoke-Button $app 'Save layout'
        Wait-Text $app '^Layout saved$'

        $saved = [IO.File]::ReadAllText($layout) | ConvertFrom-Json
        if ($saved.version -ne 2 -or @($saved.floating).Count -ne 1) {
            throw 'Expected a single persisted native floating window.'
        }
        $floating = $saved.floating[0]
        if ($floating.id -ne 72831 -or @($floating.root.panels).Count -ne 1 -or
            $floating.root.panels[0] -cne 'inspector' -or
            $floating.monitor.name -ceq 'removed-display' -or
            $floating.native[0] -ge 90000) {
            throw 'Recovery did not persist the connected monitor and original panel identity.'
        }
        Invoke-Button $app 'Dock floating panels'
        Wait-NativeWindowClosed $app $child
        Assert-DefaultWorkspace $app
        Wait-Text $app '^Capturing$'

        [void] (Wait-Ui $app $counterPattern ([System.Windows.Automation.ControlType]::Text) -MinimumAccepted ($before + 2))
        Invoke-Button $app 'Stop'
        Wait-Text $app '^Stopped$'


        # The saved native window must also be reachable after a fresh process.
        $savedBytes = [Convert]::ToBase64String([IO.File]::ReadAllBytes($layout))
        $closing = $app
        $app = $null
        Close-TestApp $closing
        Assert-FileBytes $layout $savedBytes 'Exit after redock'
        $app = Start-IsolatedApp $localState
        $child = Wait-NativeWindow $app 'Inspector' -Reachable
        Invoke-Button $app 'Dock floating panels'
        Wait-NativeWindowClosed $app $child
        Assert-DefaultWorkspace $app
        $closing = $app
        $app = $null
        Close-TestApp $closing
        Assert-FileBytes $layout $savedBytes 'Restart after monitor recovery'
        Write-Output 'PASS missing_monitor: reachable HWND, saved identity, capture continuity, redock, restart.'
    }
    finally {
        Stop-TestApp $app
    }

}
finally {
    Remove-Item -LiteralPath $root -Recurse -Force
}
