# Installs what `cargo xtask dist` built, updates over it, makes an update fail to see the old
# version come back, and uninstalls. For CI's throwaway machines: it replaces an installed copy.
$ErrorActionPreference = 'Stop'
if (-not $env:GITHUB_ACTIONS) { throw 'Only for CI: this would replace the PeetConnect installed here.' }

$version = [regex]::Match((Get-Content Cargo.toml -Raw), '(?m)^version = "(.+?)"').Groups[1].Value
$setup = (Resolve-Path "target/dist/PeetConnect-$version-setup.exe").Path
$app = "$env:LOCALAPPDATA\Programs\PeetConnect"
$data = "$env:LOCALAPPDATA\PeetConnect"

function Run($exe, $arguments) {
  # Wait for the process only (Start-Process -Wait also waits for its children).
  $p = Start-Process $exe -ArgumentList $arguments -PassThru
  $null = $p.Handle
  $p.WaitForExit()
  $p.ExitCode
}

function Assert-Version {
  foreach ($exe in 'peet', 'peet-host', 'peet-viewer') {
    $out = (& "$app\$exe.exe" --version | Out-String).Trim()
    if ($out -notmatch [regex]::Escape($version)) { throw "$exe reports '$out', not $version" }
  }
}

function Get-HostProcess {
  Get-Process peet-host -ErrorAction SilentlyContinue | Where-Object Path -eq "$app\peet-host.exe"
}

# What peet-update's apply::start does, for a version of our choosing.
function Update-To($to) {
  New-Item -ItemType Directory -Force "$data\updates" | Out-Null
  Copy-Item $setup "$data\updates\PeetConnect-$to-setup.exe" -Force
  $package = @{ url = 'https://example.invalid/'; size = (Get-Item $setup).Length
    sha256 = (Get-FileHash $setup -Algorithm SHA256).Hash.ToLower() }
  $plan = @{ from = $version; scope = 'user'; dir = $app; quiet = $true; viewer = $false
    manifest = @{ version = $to; published = ''; notes = ''; installer = $package } }
  [IO.File]::WriteAllText("$data\updates\apply.json", ($plan | ConvertTo-Json -Depth 5))
  Copy-Item "$app\peet.exe" "$data\updates\peet-apply.exe" -Force
  $code = Run "$data\updates\peet-apply.exe" @('update', '--apply', $data)
  Get-Content "$data\updates\apply.log" -Tail 8 | Write-Host
  if ($code -ne 0) { throw "peet update --apply exited with $code" }
  Get-Content "$data\updates\outcome.json" -Raw | ConvertFrom-Json
}

$code = Run $setup @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/CURRENTUSER', '/TASKS=addtopath', '/LOG=install.log')
if ($code -ne 0) { Get-Content install.log -Tail 40; throw "setup exited with $code" }
Assert-Version
Write-Host "installed $version"

# The tray starts a host, which an update has to bring back.
Start-Process "$app\peet-tray.exe"
for ($i = 0; $i -lt 60 -and -not (Get-HostProcess); $i++) { Start-Sleep -Milliseconds 500 }
$before = Get-HostProcess
if (-not $before) { throw 'the tray did not start a host' }
Start-Sleep 2

$outcome = Update-To $version
if ($outcome.error) { throw "the update failed: $($outcome.error)" }
$after = Get-HostProcess
if (-not $after -or $after.Id -eq $before.Id) { throw 'the host did not start again' }
Assert-Version
Write-Host 'updated; the host is back'

# The installer brings $version, so this one is not what it says: the copy from before returns.
$outcome = Update-To '9.9.9'
if (-not $outcome.went_back) { throw "a bad version was kept: $($outcome | ConvertTo-Json)" }
Assert-Version
for ($i = 0; $i -lt 60 -and -not (Get-HostProcess); $i++) { Start-Sleep -Milliseconds 500 }
if (-not (Get-HostProcess)) { throw 'the old host did not start again' }
$settings = Get-Content "$data\update-settings.json" -Raw | ConvertFrom-Json
if ($settings.skip -ne '9.9.9') { throw 'the bad version would be tried again' }
Write-Host 'a bad version went away again; the host is back'

$code = Run "$app\unins000.exe" @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART')
# The uninstaller finishes from a temporary copy; give it a moment.
for ($i = 0; $i -lt 60 -and (Test-Path $app); $i++) { Start-Sleep -Milliseconds 500 }
if (Test-Path $app) { Get-ChildItem $app; throw 'uninstalling left the folder behind' }
Write-Host 'uninstalled'
