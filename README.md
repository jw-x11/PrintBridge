# PrintBridge

Print from phones, tablets and laptops to a USB printer on a Windows PC, over your own Wi-Fi.

PrintBridge runs on the PC the printer is plugged into. Other devices see it as a network printer, with no app to install on them.

## Features

- **Native printing** from iPhone and iPad (AirPrint), and from clients that support IPP Everywhere or Mopria
- **Web upload page** for PDF, JPEG and PNG files, for anything with a browser
- **Print options** on the web page: copies, page range, scaling, black and white, two-sided
- **Job list** with cancel, and an optional mode that holds each job until you release it
- **Windows service** that starts with the PC
- **Setup wizard** (MSI) for the printer, names, port and firewall rules

<p>
  <img height="450" alt="image" src="https://github.com/user-attachments/assets/4882144c-d0cb-4a4f-a97e-d1bdd5c6ff0c" />
  <img height="450" alt="IMG_9554" src="https://github.com/user-attachments/assets/ce8027bf-40bc-4e9e-82af-988050ba276d" />
</p>

## Install

You need 64-bit Windows and the printer's driver.

1. Build the setup package (see below).
2. Run the `.msi` on the PC with the printer.
3. On a phone on the same Wi-Fi, open a file, choose **Print**, and pick **PrintBridge**.

The upload page is at `http://<PC-IP>:9080`. The network must be set to **Private** in Windows. If something goes wrong, check the log at `C:\ProgramData\PrintBridge\printbridge.log`.

## Stored files

PrintBridge deletes all job files when it starts, as the job list does not survive a restart. While running, it clears finished jobs (done, failed or canceled) and their files every 24 hours. Jobs waiting to print or to be released are kept. Change the interval with `cleanup_minutes` in the config file or in the setup wizard.

## Security

PrintBridge has **no password**. Anyone who can reach it on your network can print, cancel and release jobs. Use it only on a network you trust, and do not forward its ports to the internet.

## Settings

The installed settings are in `C:\Program Files\PrintBridge\config.toml`. [config.toml](config.toml) in this repository describes them. Restart the service after editing.

| Port | Used for |
|---|---|
| TCP 631 | Printing (IPP) |
| TCP 9080 | Web upload page |
| UDP 5353 | Discovery (mDNS) |

## Build from source

Requirements:

- [Rust](https://rustup.rs) with the MSVC toolchain and the Visual Studio C++ build tools
- The 64-bit portable [SumatraPDF](https://www.sumatrapdfreader.org), unzipped into a `SumatraPDF-<version>-64` folder in the project
- For the setup package only: [WiX 3.14 binaries](https://github.com/wixtoolset/wix3/releases) (`wix314-binaries.zip`), unzipped into `tools\wix314`

Build and test the server:

```powershell
cargo build --release
```

```powershell
cargo test
```

Build the setup package into `dist\`:

```powershell
pwsh installer\build.ps1
```

To run it without printing, create `config.local.toml` containing `dry_run = true`, then run `cargo run`. Received documents are saved in `spool\`. If your SumatraPDF version differs from the one in `config.toml`, set `sumatra_path` there.

## How it works

| Part | Role |
|---|---|
| IPP server | Receives jobs from AirPrint and IPP clients |
| mDNS | Lets devices find the printer |
| Raster decoder | Turns Apple and PWG raster pages into PDF |
| Job queue | Prints one job at a time |
| SumatraPDF | Sends the document to the Windows printer |

The server is written in Rust. The source is in [src/](src/) and the installer in [installer/](installer/).

## License

Copyright (C) 2026 Junxi Wu

PrintBridge is free software: you can redistribute it and modify it under the terms of the [GNU General Public License, version 3](LICENSE). It comes with no warranty. If you share it, changed or not, you must share its source code under the same license.

The setup package also contains [SumatraPDF](https://github.com/sumatrapdfreader/sumatrapdf), a separate program under the GPLv3 with parts under other licenses. Its program is not part of this repository. Its license files and a notice saying where the source is are in [installer/sumatrapdf/](installer/sumatrapdf/), and the package installs them. If you publish a package, put that notice in the release description and attach SumatraPDF's source for the same version.
