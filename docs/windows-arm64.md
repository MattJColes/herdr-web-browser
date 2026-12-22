# Can Desktop on Snapdragon show the browser live view?

[Browser #25](https://github.com/MattJColes/herdr-web-browser/issues/25) · Allow 10–15 minutes plus reboots.

Test whether adding Microsoft's ARM64 console host to x64 Core lets Desktop display a continuous Kitty image stream. [Core #36](https://github.com/herdrdev/herdr-core/issues/36) confirmed terminal replies on this setup. We still need to see a moving page. This test excludes the herdr TUI in Windows Terminal.

## Setup

Use Windows 11 ARM64, an existing x64 Desktop and x64 Core 0.1.23 under emulation, Edge or Chrome, and the installed browser CLI (v1.10.1 or later; check `herdr-web-browser --version`, as older ones lack `--close-on-exit`). No admin rights needed. Install any pending Desktop update before A so both runs use the same version. Use ordinary PowerShell in the root of this checkout. Record Windows build, screen scaling, Desktop, Core and browser versions. Save work before rebooting.

The [script](../tests/windows-arm64.ps1) runs the installed CLI with a temporary config and a local test page. It shares the browser profile and ignores your normal config, including custom browser paths. **Use a brand-new local Desktop terminal each time.** The view closes that terminal's browser tab on exit. Keep the same window size and scale for both runs.

## A. Baseline

In a new Desktop terminal, run the following. Record the console host path for this shell's parent before starting the view.

```powershell
$holder = (Get-CimInstance Win32_Process -Filter "ProcessId=$PID").ParentProcessId
Get-CimInstance Win32_Process -Filter "ParentProcessId=$holder" |
    Where-Object Name -in 'OpenConsole.exe','conhost.exe' | Select-Object Name,ExecutablePath
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\tests\windows-arm64.ps1
```

Both runs force Kitty so that only the host changes. A blank pane or raw escape data is a failure. Press Ctrl+Q to exit. If the baseline already passes, stop and report the host path. If no host was listed, check the Core holder's children in Task Manager or Process Explorer before drawing conclusions.

## B. Add the host and repeat

Quit Desktop. In a separate PowerShell outside Desktop, check that the Core directory is the installation Desktop uses. The script uses `HC_INSTALL_DIR` if set, otherwise `%LOCALAPPDATA%\Programs\herdr-core`.

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\tests\windows-arm64.ps1 -StageHost
```

This downloads the [Microsoft package pinned by Core](https://github.com/herdrdev/herdr-core/blob/v0.1.23/scripts/fetch-conpty.ps1), checks the package, installed DLL and ARM64 host hashes, then adds only `conpty\arm64\OpenConsole.exe`. It refuses to overwrite an existing host. Keep the printed path. If staging fails, stop here.

Reboot, launch Desktop, and repeat A in a **new** terminal. A server restart can leave the old terminal holder alive. Confirm the host is the exact path printed by the script. A different or unknown host makes the result inconclusive.

## Record on the draft PR

| Check | A | B |
| --- | --- | --- |
| Host path and versions | | |
| Read “Snapdragon 4827” at 100% without zoom | | |
| Counter refreshes for 30 seconds without blanking or encoded text | | |
| Click changes button to “Clicked” | | |
| Scroll to “Bottom 9274”, return and resize twice without stale frames | | |

Attach cropped screenshots of the test page only. A failing A and fully passing B warrants testing renderer detection and proposing Core packaging and update changes. If B fails under the correct host, record the first failed check and keep the blocks fallback. Leave #25 open pending results.

## Roll back

Only if staging succeeded, quit Desktop, reboot and before reopening Desktop remove **only the file the script added**. Use the printed path and cancel if Core has updated since the test.

```powershell
$added = Read-Host 'Full path printed after Added'
if ($added -notlike '*\conpty\arm64\OpenConsole.exe' -or
    (Get-FileHash -LiteralPath $added).Hash -ne 'ed7622fd0d3bedc9ab9f122f5e58edf0def9e7999224f52dd395ba9f54edbe09') {
    throw 'Unexpected path or file. Leave it in place.'
}
Remove-Item -LiteralPath $added -Confirm
```

Open a new Desktop terminal and check the host again. Normal browser sessions still use the original renderer settings.
