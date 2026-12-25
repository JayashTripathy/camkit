# Installs camkit on Windows, without Rust. In PowerShell:
#
#   irm https://camkit-docs.vercel.app/install.ps1 | iex
#
# $env:CAMKIT_VERSION = "v0.0.3"     installs that version instead of the latest.
# $env:CAMKIT_INSTALL_DIR = "C:\x"   installs there instead of %LOCALAPPDATA%\Programs\camkit.

# In a block of its own, so that no setting stays behind in the user's shell. Errors are thrown, as
# "exit" would close the window.
& {
  $ErrorActionPreference = "Stop"
  # Windows PowerShell 5.1 downloads very slowly while it draws progress.
  $ProgressPreference = "SilentlyContinue"
  [Net.ServicePointManager]::SecurityProtocol =
    [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

  if (-not [Environment]::Is64BitOperatingSystem) {
    throw "camkit: there is no ready-made build for 32-bit Windows"
  }

  $releases = "https://github.com/JayashTripathy/camkit/releases"
  if ($env:CAMKIT_VERSION -and $env:CAMKIT_VERSION -ne "latest") {
    $from = "$releases/download/v" + $env:CAMKIT_VERSION.TrimStart("v")
  } else {
    $from = "$releases/latest/download"
  }
  $dir = $env:CAMKIT_INSTALL_DIR
  if (-not $dir) { $dir = Join-Path $env:LOCALAPPDATA "Programs\camkit" }
  # Windows on ARM runs this one too.
  $file = "camkit-x86_64-pc-windows-msvc.zip"

  $tmp = Join-Path ([IO.Path]::GetTempPath()) ("camkit-" + [Guid]::NewGuid())
  New-Item -ItemType Directory $tmp | Out-Null
  try {
    $zip = Join-Path $tmp $file
    Write-Host "Downloading $file"
    Invoke-WebRequest -UseBasicParsing "$from/$file" -OutFile $zip
    Invoke-WebRequest -UseBasicParsing "$from/$file.sha256" -OutFile "$zip.sha256"

    $want = ((Get-Content "$zip.sha256" -TotalCount 1) -split " ")[0]
    $got = (Get-FileHash $zip -Algorithm SHA256).Hash
    if ($want -ne $got) { throw "camkit: the checksum of $file is wrong; nothing was installed" }

    Expand-Archive $zip (Join-Path $tmp "files")
    New-Item -ItemType Directory -Force $dir | Out-Null
    $exe = Join-Path $dir "camkit.exe"
    # Windows does not let a running program be replaced, but lets it be renamed.
    Remove-Item "$exe.*.old" -Force -ErrorAction SilentlyContinue
    if (Test-Path $exe) { Move-Item $exe "$exe.$([Guid]::NewGuid()).old" }
    Copy-Item (Join-Path $tmp "files\camkit.exe") $exe
    Remove-Item "$exe.*.old" -Force -ErrorAction SilentlyContinue
  } finally {
    Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
  }

  $version = & $exe --version
  if ($LASTEXITCODE -ne 0) { throw "camkit: $exe was installed but does not start" }
  Write-Host "Installed $version to $exe"

  # Read and written unexpanded, so that entries such as %USERPROFILE%\bin stay as they are.
  $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $true)
  try {
    $path = [string]$key.GetValue("Path", "", "DoNotExpandEnvironmentNames")
    if (($path -split ";") -notcontains $dir) {
      $new = (@($path.TrimEnd(";"), $dir) | Where-Object { $_ }) -join ";"
      $key.SetValue("Path", $new, "ExpandString")
      # Setting any variable this way tells running programs that the environment changed.
      [Environment]::SetEnvironmentVariable("CAMKIT_INSTALLER", $null, "User")
      Write-Host "Added $dir to your PATH. Terminals that are already open need a restart."
    }
  } finally {
    $key.Close()
  }
  if (($env:Path -split ";") -notcontains $dir) { $env:Path = "$env:Path;$dir" }
}
