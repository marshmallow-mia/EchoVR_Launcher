# Starts the packaged Windows launcher as players do, before it is released (release.yml):
# from the zip, as an update of the current release, and from the installer. It also lets the
# Server host download Echo-RS. Any of them failing fails the release.
# Usage (on Windows, as a user without a launcher): windows-start-test.ps1 <folder with the packages> <version> <screenshot folder>
param([string]$Pkg, [string]$Version, [string]$Shots)
$ErrorActionPreference = "Stop"
$data = "$env:LOCALAPPDATA\EchoVR_Launcher"
$log = "$data\logs\EchoVR_Launcher.log"
New-Item -ItemType Directory -Force $Shots | Out-Null

function Stop-Launcher {
    Get-Process EchoVR_Launcher, echo-rust-server -ErrorAction SilentlyContinue | Stop-Process -Force
    Start-Sleep 2
}

# Starts $Exe and fails unless its window is up 20 s later and its log says it's $Want.
function Test-Start([string]$Name, [string]$Exe, [string]$Want, [string[]]$Arguments = @()) {
    Remove-Item $log -ErrorAction SilentlyContinue
    $p = if ($Arguments) { Start-Process $Exe -ArgumentList $Arguments -PassThru } else { Start-Process $Exe -PassThru }
    $null = $p.Handle
    if ($p.WaitForExit(20000)) { throw ("{0}: the launcher ended with 0x{1:X8}" -f $Name, $p.ExitCode) }
    $p.Refresh()
    Add-Type -AssemblyName System.Drawing, System.Windows.Forms
    $b = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
    $bmp = New-Object System.Drawing.Bitmap $b.Width, $b.Height
    [System.Drawing.Graphics]::FromImage($bmp).CopyFromScreen($b.Location, [System.Drawing.Point]::Empty, $b.Size)
    $bmp.Save("$Shots\$Name.png")
    $text = Get-Content $log -Raw
    Write-Host $text
    if ($text -notmatch [regex]::Escape("Echo VR Launcher v$Want starting")) { throw "${Name}: the log doesn't say that $Want started" }
    if ($text -match "fatal:|panicked") { throw "${Name}: the log has an error" }
    if ($p.MainWindowHandle -eq 0) { throw "${Name}: there is no window" }
    Write-Host "OK ${Name}: '$($p.MainWindowTitle)' is up"
    Stop-Launcher
}

# 1. From the zip.
$new = Join-Path $env:RUNNER_TEMP "new"
Expand-Archive "$Pkg\Echo_VR_Launcher-$Version-windows.zip" $new
Test-Start "zip" "$new\EchoVR_Launcher\EchoVR_Launcher.exe" $Version

# 2. The Server host downloads Echo-RS (no server starts: none is set up).
$p = Start-Process "$new\EchoVR_Launcher\EchoVR_Launcher.exe" -ArgumentList "--server-host" -PassThru
$server = "$data\server-host\bin\echo-rust-server.exe"
for ($i = 0; $i -lt 60 -and -not (Test-Path $server); $i++) { Start-Sleep 1 }
Get-Content "$data\server-host\console.log" -ErrorAction SilentlyContinue | Write-Host
if (-not (Test-Path $server)) { throw "server-host: Echo-RS wasn't downloaded" }
Write-Host "OK server-host: Echo-RS is there"
Stop-Launcher

# 3. As the current release updates itself (self_update.rs): its files go aside as .old, the
# new ones in, and the new launcher starts with --after-update and the old one's process id.
$rel = Invoke-RestMethod "https://api.github.com/repos/marshmallow-mia/EchoVR_Launcher/releases/latest" -Headers @{ Authorization = "Bearer $env:GH_TOKEN" }
$from = $rel.tag_name.TrimStart("v")
$old = Join-Path $env:RUNNER_TEMP "old"
Invoke-WebRequest "https://github.com/marshmallow-mia/EchoVR_Launcher/releases/download/v$from/Echo_VR_Launcher-$from-windows.zip" -OutFile "$old.zip"
Expand-Archive "$old.zip" $old
$dir = "$old\EchoVR_Launcher"
Test-Start "before-update" "$dir\EchoVR_Launcher.exe" $from
$running = Start-Process "$dir\EchoVR_Launcher.exe" -PassThru
Start-Sleep 5
foreach ($f in Get-ChildItem "$new\EchoVR_Launcher" -File) {
    if (Test-Path "$dir\$($f.Name)") { Rename-Item "$dir\$($f.Name)" "$($f.Name).old" }
    Copy-Item $f.FullName $dir
}
Get-Process EchoVR_Launcher | Stop-Process -Force
Test-Start "update" "$dir\EchoVR_Launcher.exe" $Version @("--after-update", "$($running.Id)")
if (Get-ChildItem $dir -Filter *.old) { throw "update: the old files are still there" }
Write-Host "OK update: from $from"

# 4. The installer, over nothing.
$p = Start-Process "$Pkg\Echo_VR_Launcher-$Version-windows-setup.exe" -ArgumentList "/S" -PassThru -Wait
if ($p.ExitCode -ne 0) { throw "installer: ended with $($p.ExitCode)" }
Stop-Launcher
Test-Start "installer" "$env:LOCALAPPDATA\Programs\EchoVR_Launcher\EchoVR_Launcher.exe" $Version
