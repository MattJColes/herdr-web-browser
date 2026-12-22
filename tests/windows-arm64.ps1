# Run in a fresh Desktop terminal. Use -StageHost separately, outside Desktop.
param([switch]$StageHost)
$ErrorActionPreference = 'Stop'

function Assert-Hash($Path, $Expected) {
    if ((Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash -ne $Expected) {
        throw "Unexpected SHA256 for $Path. Stop and check the Core version."
    }
}

function Install-TestHost($Core, $Temp) {
    $conpty = Join-Path $Core 'conpty'
    $target = Join-Path $conpty 'arm64\OpenConsole.exe'
    if (Test-Path -LiteralPath $target) { throw "Already present. Leaving $target untouched." }
    Assert-Hash (Join-Path $conpty 'conpty.dll') '39fba2713e2495117b1591ae8c32a3b904bea7aa66069cf7815e2844c76d75d8'

    # Same Microsoft package as herdr-core 0.1.23. Keep the x64 DLL for the x64 process.
    $zip = Join-Path $Temp 'conpty.zip'
    $url = 'https://github.com/microsoft/terminal/releases/download/v1.24.11911.0/Microsoft.Windows.Console.ConPTY.1.24.260710001.nupkg'
    Invoke-WebRequest -UseBasicParsing -Uri $url -TimeoutSec 60 -OutFile $zip
    Assert-Hash $zip '9382ad7becb7e4d84e300578d8e4f4df28f43d979d9055d978c42913c47e0e9d'
    Expand-Archive -LiteralPath $zip -DestinationPath $Temp
    $exe = Join-Path $Temp 'build/native/runtimes/arm64/OpenConsole.exe'
    Assert-Hash $exe 'ed7622fd0d3bedc9ab9f122f5e58edf0def9e7999224f52dd395ba9f54edbe09'
    [IO.Directory]::CreateDirectory((Split-Path $target)) | Out-Null
    [IO.File]::Copy($exe, $target, $false)
    Write-Output "Added $target. Reboot before opening a new Desktop terminal."
}

# Read the machine value. x64 Core runs its shells emulated, where the process sees AMD64.
$arch = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Environment').PROCESSOR_ARCHITECTURE
if ($arch -ne 'ARM64') { throw "Windows ARM64 only. This machine is $arch." }
$tempDir = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
$previous = $env:HERDR_PLUGIN_CONFIG_DIR
New-Item -ItemType Directory -Path $tempDir | Out-Null
try {
    if ($StageHost) {
        $coreDir = if ($env:HC_INSTALL_DIR) { $env:HC_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs/herdr-core' }
        Install-TestHost $coreDir $tempDir
        return
    }
    if (!$env:HC_TERMINAL_ID) { throw 'Run the view inside a new local herdr Desktop terminal.' }
    $html = @'
<body style="height:200vh;font:16px sans-serif">
<p>Read at 100%: Snapdragon 4827. Scroll to the bottom and back.</p>
<button onclick="this.textContent='Clicked'">Click me</button>
<span id="tick"></span><script>setInterval(()=>document.getElementById('tick').textContent=Date.now(),250)</script>
<p style="margin-top:140vh">Bottom 9274</p>
'@
    $url = 'data:text/html;base64,' + [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($html))
    $env:HERDR_PLUGIN_CONFIG_DIR = $tempDir
    @('view_renderer = "kitty"', "home_page = `"$url`"") | Set-Content -LiteralPath (Join-Path $tempDir 'config.toml') -Encoding ASCII
    herdr-web-browser view --own-tab --close-on-exit
    if ($LASTEXITCODE) { throw "Browser exited with $LASTEXITCODE" }
} finally {
    $env:HERDR_PLUGIN_CONFIG_DIR = $previous
    Remove-Item -LiteralPath $tempDir -Recurse -Force
}
