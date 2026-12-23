# Development environment

Commands and versions here are a starting point. If something has changed upstream, fix this page in the same PR as the code that needed it.

## Bench hardware (M0 and M1)

| Item | Purpose |
| --- | --- |
| Raspberry Pi Pico 2 (RP2350), e.g. Pico 2 H | Bench analyzer for M1 firmware |
| Raspberry Pi Pico (RP2040) running [debugprobe](https://github.com/raspberrypi/debugprobe), or the official Raspberry Pi Debug Probe | SWD flashing and debugging of the bench board |
| Breadboard, jumper wires | Wiring |
| 100 Ω resistors | Self-test loopback. Put one in series in each generator-to-capture jumper, so a firmware mistake that sets both pins as outputs can't damage them: 100 Ω keeps a fault current at about 16 mA or less. Don't go much higher: with about 10 pF on the input, 330 Ω gives a 10 to 90 % rise of about 7 ns, against a half period of 18.5 ns at 27 MHz. |
| 47 Ω resistors | Series-resistor experiments matching the board's tap (33 to 100 Ω), with the 100 Ω ones above |
| Micro-USB data cables | One per board |
| Multimeter | M2 continuity check between SP1 and slot A |

To make an RP2040 Pico into a debug probe:
1. Download the Pico build of debugprobe (`debugprobe_on_pico.uf2`) from its [releases](https://github.com/raspberrypi/debugprobe/releases).
2. Hold BOOTSEL while plugging the Pico in.
3. Copy the UF2 onto the `RPI-RP2` drive. Doing this from Windows Explorer is simplest.

Then wire the probe to the target:
- **SWD:** probe GP2 to SWCLK, probe GP3 to SWDIO, and ground to ground. Use the target's 3-pin debug header.
- **UART bridge (optional):** probe GP4 (TX) to target RX, and probe GP5 (RX) to target TX.

Check the pin mapping against the debugprobe README for the release you use.

## Toolchain

```sh
# Rust (stable) and the targets SP1der builds for
rustup toolchain install stable
rustup target add thumbv8m.main-none-eabihf   # RP2350 firmware (Arm cores)
rustup target add wasm32-unknown-unknown      # sp1der-core in the browser

# probe-rs: flashing, debugging and RTT/defmt logs over the debug probe
# (on Arch, building it needs: sudo pacman -S --needed pkgconf systemd-libs)
cargo install probe-rs-tools --locked
```

Optional extras:
- `picotool`, for RP2350 BOOTSEL operations without mass storage (packaged in the AUR on Arch);
- PulseView, for viewing VCD exports;
- KiCad, for hardware work. On WSL2 setups, run KiCad natively on Windows.

## WSL2 (Windows 11 host)

WSL2 can't see USB devices by default. Use [usbipd-win](https://github.com/dorssel/usbipd-win) to share them from Windows.

**One-time setup on Windows** (admin PowerShell):

```powershell
winget install --exact dorssel.usbipd-win
usbipd list                      # find the BUSID of each Pico / probe
usbipd bind --busid <BUSID>      # once per device *per USB mode*; needs admin
```

A Pico enumerates as a different USB device in BOOTSEL mode (`2e8a:000f` on an RP2350) than when running firmware. A bind made in one mode doesn't cover the other. Either:
- bind again while the board is in BOOTSEL, or
- add an auto-bind policy for the BOOTSEL ID: `usbipd policy add --effect Allow --operation AutoBind --hardware-id 2e8a:000f`.

The analyzer running SP1der firmware is a third USB device ID, `1209:0001` (`VENDOR_ID` and `PRODUCT_ID` in `sp1der_proto::usb`). That is a provisional [pid.codes](https://pid.codes) test ID for development; it will change to an allocated product ID before boards are distributed, and this page with it. Bind it once while the firmware runs, or add an auto-bind policy so it is shared again after every reflash or reset:

```powershell
usbipd bind --hardware-id 1209:0001
# or, to cover every re-enumeration:
usbipd policy add --effect Allow --operation AutoBind --hardware-id 1209:0001
```

This setup hasn't been verified end to end yet. Update this section with what actually works.

**Each session** (a normal Windows terminal; leave it running):

```powershell
usbipd attach --wsl --busid <BUSID> --auto-attach
```

`--auto-attach` re-attaches the device whenever it re-enumerates, for example after a reset, after entering BOOTSEL, or after flashing. This only works if each USB mode has been bound, as described above. Without `--auto-attach`, the board drops out of WSL every time and an agent loop stalls.

**Inside WSL**, enable systemd so udev runs. Add this to `/etc/wsl.conf`, then run `wsl --shutdown` from Windows:

```ini
[boot]
systemd=true
```

Then give your user access to Raspberry Pi USB devices (vendor ID `2e8a`) with `/etc/udev/rules.d/60-sp1der.rules`:

```
SUBSYSTEM=="usb", ATTRS{idVendor}=="2e8a", MODE="0666"
KERNEL=="ttyACM*", ATTRS{idVendor}=="2e8a", MODE="0666"
```

```sh
sudo udevadm control --reload && sudo udevadm trigger
```

`sp1der` talks to the analyzer through usbfs (`/dev/bus/usb/...`, via `nusb`), so it also needs a rule for the analyzer's ID. Add it to the same file:

```
SUBSYSTEM=="usb", ATTRS{idVendor}=="1209", ATTRS{idProduct}=="0001", MODE="0666"
```

`MODE="0666"` is deliberately permissive for a single-user dev VM. When the analyzer gets its allocated product ID, replace `0001` here and in the usbipd commands above.

Check the analyzer is visible:

```sh
lsusb -d 1209:0001     # the analyzer, while its firmware runs
sp1der info            # opens it and prints what the firmware reports
```

`sp1der` finds the analyzer by its capture interface (class `FF`/`53`/`01`), not by the ID, so the rule above only grants access. If `sp1der info` reports no analyzer, check in this order: the board is attached to WSL (`usbipd list` on Windows shows it as `Attached`), `lsusb` lists it, and the udev rule applied (unplug and replug after `udevadm trigger`). With several analyzers attached, pick one with `--device SERIAL`; the error lists the serial numbers it found.

**Other WSL2 notes:**

- **Keep the repo in the WSL filesystem** (`~/...`), not under `/mnt/c`. Builds across the Windows boundary are much slower.
- **One side at a time.** A USB device is attached to either Windows or WSL, never both. To use the browser GUI (WebUSB in Windows Chrome), first run `usbipd detach --busid <BUSID>`.
- **Prefer probe-rs or picotool over drag-and-drop.** Mounting the BOOTSEL USB drive inside WSL depends on kernel drivers; probe-rs and picotool talk to the device directly.
- **Fallback:** WSL can run Windows executables directly. Once `sp1der` has Windows builds, `sp1der.exe` (including `sp1der.exe mcp`) can be called from WSL and use the board through Windows' own USB stack, with no usbipd at all. This is also how most Windows users will run it.

## Console prep (M2 and later)

- **Slot A for captures.** Put the SD Gecko (or any device you want to capture) in **slot A**. SP1der can't see slot B or SP2.
- **When Swiss is needed.** It's needed for SD Gecko captures and homebrew test programs. Boot ROM and plain memory card traffic can be captured without it.
- **Booting Swiss without soldering:** use a game-save exploit (recommended for now).
  - **What you need:** a supported retail game, plus a memory card holding both the exploit save and Swiss as a `.gci` file. See the [GC-Forever homebrew guide](https://www.gc-forever.com/wiki/index.php?title=Booting_Homebrew) for supported games, regions, and how to get the files onto the card.
  - **Card slot (unverified):** ideally the exploit card goes in slot B, so slot A stays free for the SD Gecko. Whether a given game loads its save from slot B is unverified and varies by game, so check your game first.
- **Booting Swiss with a modchip:** a permanent PicoBoot install also works, but requires soldering inside the console.
