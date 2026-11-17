# System76 Power Management (Enhanced Fork)

**system76-power** is a utility for managing graphics, power profiles, and display settings.

This fork extends the original [System76 power management daemon](https://github.com/pop-os/system76-power) with additional features for automatic power optimization, display refresh rate management, and runtime GPU switching.

---

## Table of Contents

- [New Features in This Fork](#new-features-in-this-fork)
- [AC Power Auto-Switching](#ac-power-auto-switching)
- [Display Management](#display-management)
- [Runtime GPU Switching](#runtime-gpu-switching)
- [Switchable Graphics](#switchable-graphics)
- [Power Profiles](#power-profiles)
- [Configuration](#configuration)
- [Charge Thresholds](#charge-thresholds)
- [Authorization](#authorization)
- [CLI Reference](#cli-reference)
- [Desktop Environment Compatibility](#desktop-environment-compatibility)
- [Troubleshooting](#troubleshooting)
- [Hotplug Detection](#hotplug-detection)

---

## New Features in This Fork

| Feature | Description |
|---------|-------------|
| **AC Power Auto-Switching** | Automatically switch power profiles when AC adapter is plugged/unplugged |
| **Configurable Device Policies** | `[profile] [usb] [audio] [wifi] [pci] [radio] [cpu]` sections drive every knob per profile |
| **Display Refresh Rate Management** | Per-profile refresh rate settings (e.g., 165Hz on performance, 60Hz on battery) |
| **Display Mode Switching** | Change resolution AND refresh rate based on AC power state |
| **Runtime GPU Switching** | Switch graphics modes without rebooting |
| **dGPU Runtime D3** | `NVreg_DynamicPowerManagement=0x02` for hybrid/compute modes |
| **Charge Thresholds** | Generic `charge_control_*` sysfs or Lenovo `conservation_mode` |
| **`doctor` Audit** | Read-only `OK`/`DRIFT`/`SKIP` report for every setting; needs no root and works with the daemon stopped |
| **SIGHUP Reload** | Re-read the config and re-apply the active profile without restarting |
| **KDE Wayland Support** | Display management for KDE Plasma via `kscreen-doctor` |
| **AMD P-State Fixes** | Proper frequency scaling for `amd-pstate` and `amd-pstate-epp` drivers |
| **RyzenAdj Integration** | Fine-grained AMD CPU power limit control |
| **Caller Authorization** | polkit checks who is asking before graphics changes and charge-threshold changes |

---

## AC Power Auto-Switching

Automatically switch power profiles based on AC adapter connection state.

### How It Works

- The kernel tells the daemon when a power supply changes (**Netlink uevents**).
  There is no polling: the daemon sleeps until something happens.
- You are on AC when any external power supply is online. That means `Mains`,
  any `USB*` type (`USB`, `USB_C`, `USB_PD`, … — this is how USB-C chargers show
  up) or `Wireless`.
- Batteries of mice, keyboards and other peripherals (`scope = Device`) are ignored.
- Power supplies can appear and disappear, for example a USB-C charger that only
  exists in sysfs while it is plugged in. The daemon re-checks after every change.

### Behavior

| AC State | Action |
|----------|--------|
| **Plugged in** | Switch to Balanced profile |
| **Unplugged** | Switch to Battery profile |

### Manual Override

If you pick a profile by hand, the daemon keeps it until you next plug in or
unplug the charger. At that point auto-switching takes over again: unplugging
switches to Battery, plugging in switches to Balanced.

### Refresh Rate on AC

While the charger is plugged in, the display stays at the Balanced refresh rate
(the AC display lock), even if you switch profiles by hand. Unplugging always
releases the lock, and the active profile's refresh rate is applied, even when
the profile itself does not change.

### Configuration

```ini
[auto_switch]
enabled = true
```

---

## Display Management

Manage display refresh rates and resolutions based on power profiles or AC state.

### Supported Backends

| Desktop Environment | Backend Tool | Status |
|--------------------|--------------|--------|
| GNOME Wayland | `gnome-randr` | ✅ Full support |
| KDE Plasma Wayland | `kscreen-doctor` | ✅ Full support |
| X11 (any DE) | `xrandr` | ✅ Full support |
| Hyprland | `hyprctl` | ✅ Full support |
| Sway and other wlroots compositors | `wlr-randr` | ✅ Full support |

### Method 1: Profile-Based Refresh Rate

Set different refresh rates for each power profile:

```ini
[refresh_rate]
enabled = true
battery = 60        # Hz when on battery profile
balanced = 60       # Hz when on balanced profile
performance = 165   # Hz when on performance profile
```

**Use case:** You want the display to match your power profile. When you manually switch to Performance mode for gaming, the refresh rate increases automatically.

> **AC display lock:** When `[auto_switch]` is enabled and the laptop is plugged into AC power, the daemon pins the AC refresh rate (or `[display_modes]` AC mode) for as long as the charger stays connected. Manual profile changes while plugged in will not lower the refresh rate. Unplugging the charger clears this lock and applies the active profile's refresh rate.

### Method 2: AC-Based Display Mode Switching

Change both resolution AND refresh rate when AC power state changes:

```ini
[display_modes]
enabled = true

# Simple method: resolution + refresh rate
ac_resolution = "2560x1440"
ac_refresh_rate = 165
battery_resolution = "1920x1080"
battery_refresh_rate = 60
```

**Use case:** You want maximum quality when plugged in (native resolution, high refresh) and power savings on battery (lower resolution, 60Hz).

### Method 3: Explicit Mode Strings

For precise control, including VRR (Variable Refresh Rate):

```ini
[display_modes]
enabled = true
ac_mode = "2560x1440@165.001+vrr"
battery_mode = "1920x1080@60.002"
```

Get available mode strings from:
- GNOME: `gnome-randr query | grep eDP`
- KDE: `kscreen-doctor --outputs`
- X11: `xrandr --query`

### Features

- **Dynamic mode discovery** — queries available modes at runtime
- **VRR support** — preserves Variable Refresh Rate when available
- **Fuzzy matching** — tolerates minor refresh rate differences (e.g., 60.002 matches 60)
- **Built-in display detection** — automatically finds eDP/LVDS laptop displays
- **Session follow-up** — the profile's refresh rate is re-applied when a
  graphical session starts or restarts, and transient failures are retried

### How Display Tools Are Run

The daemon runs as root. The display tools (`gnome-randr`, `xrandr`, `hyprctl`, …)
talk to your compositor, which runs as you. So the daemon does not trust them:

- **They run as your user, not as root.** They get a clean environment with only
  the session variables they need.
- **They have a time limit.** A tool that takes longer than 10 seconds is killed.
- **They have an output limit.** A tool may print at most 1 MiB.
- **One change at a time.** Display changes run in order, so an old, slow change
  can never overwrite a newer one.
- **Fans never wait for them.** If your compositor hangs, fan control keeps
  running. A profile switch waits at most for the one tool that is already running.

If a tool hits a limit, the daemon logs the error and tries again later.

---

## Runtime GPU Switching

Switch graphics modes **without rebooting** on supported hardware.

### Usage

You do not need `sudo` when you are logged in at the machine. You do need it
over SSH or from another session. See [Authorization](#authorization).

```bash
# Switch to integrated graphics (no reboot required)
sudo system76-power graphics runtime integrated

# Switch to hybrid mode and wait for completion (including background initramfs)
sudo system76-power graphics runtime hybrid --wait

# Switch to compute mode
sudo system76-power graphics runtime compute

# Query status and stage of the most recent runtime switch
system76-power graphics runtime --status
```

### Options

- `--wait`: Wait until the switch **and** the initramfs rebuild are finished.
  Useful in scripts, on a TTY or over SSH. It returns at once if there was
  nothing to change, and it warns if the display manager could not be restarted.
  It listens for the D-Bus signals `GraphicsModeChanged`, `GraphicsSwitchFailed`
  and `GraphicsInitramfsDone`.
- `--status`: Show the report of the last switch: the stage it reached, whether
  it succeeded, whether it was rolled back, and whether the display manager came
  back (`dm_restart_error` if not). `in_progress` stays `true` until the
  initramfs rebuild is done. The report is stored in
  `/run/system76-power/graphics-switch.json`.

### How It Works

1. **Check first, change nothing yet.** The daemon checks the mode name (unknown
   names get `InvalidArgs`), checks that you are allowed to switch, and looks at
   the current state: which drivers are loaded and which display connectors are
   in use. If there is nothing to do (`from == to`) or the switch is not
   possible, it stops here and touches no hardware.
2. **Never remove the GPU that drives your screen.** If a display is connected
   to the dGPU, the switch is refused. If the daemon cannot read a connector, or
   cannot tell which GPU drives it, the switch is also refused. It does not guess.
3. **One switch at a time.** Only one graphics mode change (runtime or
   boot-time) runs at once, until its initramfs rebuild has finished. Other
   graphics queries are refused only while the hardware is being switched.
4. **The display manager comes back.** The daemon stops the display manager
   (GDM, SDDM, LightDM, greetd) when needed and starts it again afterwards,
   whether the switch worked or failed. If the restart fails, it tries once more
   and then reports `dm_restart_error`.
5. **Your text consoles keep working.** Only framebuffers that belong to the
   NVIDIA GPU are unbound, so the TTYs on the iGPU stay usable.
6. **Drivers are unloaded and loaded.** On teardown the NVIDIA modules and
   `nouveau` are unloaded. If any of them is still listed in `/proc/modules`, the
   switch stops instead of pulling the device away. On bring-up the daemon loads
   the drivers with `nvidia-drm modeset=1`, loads `nvidia_uvm`, waits for udev
   and waits for the DRM card to appear.
7. **Failures are rolled back.** If a step fails, the daemon puts back the
   configuration files and the NVIDIA systemd unit states exactly as they were,
   unloads what it had loaded, and starts the display manager. If the driver
   cannot be unloaded during rollback, the GPU is left attached, because
   something is still using it, and the rollback is reported as incomplete.
8. **GPU power management is set a little later.** `power/control` is written
   five seconds after bring-up. Doing it earlier can suspend the GPU before the
   driver is ready. If another switch or power change starts in the meantime, the
   old pending write is dropped.
9. **The initramfs is rebuilt in the background** after a successful switch, so
   the next boot uses the same mode.

### Display Manager Restart Policy

Configure how the display manager is handled in `/etc/system76-power.conf`:

```ini
[graphics]
# Options: "always" (default), "auto", "never"
runtime_restart_dm = "always"
```

- `always`: Stop and restart the display manager on every runtime switch.
- `auto`: Only do it when drivers have to be unloaded. For example, Integrated →
  Hybrid on a Wayland compositor does not need it.
- `never`: Never stop or restart the display manager. If drivers have to be
  unloaded while a process still uses the GPU, the switch fails early. It also
  fails if the daemon cannot tell (it finds the processes by scanning `/proc`).

### Discrete Mode (Reboot Required)

You cannot switch to `nvidia` (discrete) mode at runtime, because Wayland
compositors keep using the GPU they started on. Run
`sudo system76-power graphics nvidia` and reboot instead.

### D-Bus Interface

```
Method: SetGraphicsRuntime(vendor: &str) — the caller must be authorized
Method: GetGraphicsSwitchStatus() -> (status: &str)
Signal: GraphicsModeChanged(mode: &str) — emitted when live switch completes
Signal: GraphicsSwitchFailed(target: &str, stage: &str, error: &str, rolled_back: bool)
Signal: GraphicsInitramfsDone(mode: &str, success: bool)
```

---

## Switchable Graphics

Switchable graphics is a feature for laptops and all-in-one PCs. It is not supported on desktops.

### Traditional Mode Switching (Reboot Required)

```bash
# These commands require a reboot to take effect
sudo system76-power graphics integrated
sudo system76-power graphics hybrid
sudo system76-power graphics nvidia
sudo system76-power graphics compute
```

These commands do not leave a half-finished change behind:

- Each configuration file is written to a temporary file first and then renamed
  into place (an atomic write). A full disk or a crash cannot leave a
  half-written file.
- If writing the configuration or rebuilding the initramfs fails, the previous
  configuration and NVIDIA systemd unit states are restored. You never end up
  with a mode selected for the next boot whose initramfs was not built.

### Discrete GPU Power

```bash
system76-power graphics power          # show the current state
system76-power graphics power auto     # do what the current mode needs
system76-power graphics power on
system76-power graphics power off
```

`power off` removes the dGPU from the PCI bus. There is no teardown and no
rollback, so the daemon only does it when nothing can be using the GPU:

- the graphics mode is integrated (no NVIDIA or `nouveau` driver loaded),
- no display is connected to a dGPU connector,
- no process has the device open.

Otherwise it refuses. Switch to integrated graphics first. Power changes are
also refused while a graphics mode change is running.

### Integrated

The integrated graphics controller on the Intel or AMD CPU is used exclusively.

- Lower graphical performance with longer battery life
- External displays connected to dGPU ports cannot be used

### NVIDIA

The dGPU (NVIDIA) is used exclusively.

- Higher graphical performance at the expense of shorter battery life
- Allows using external displays

### Hybrid

Enables PRIME render offloading. The iGPU is used as the primary renderer, with the ability to have specific applications render using the dGPU.

**Requirements:**
- NVIDIA drivers 435.17 or later for PRIME render offloading
- NVIDIA drivers 450.57 or later for display offload sinks ("reverse PRIME")

**Launching applications on dGPU:**

```bash
# Vulkan applications
__NV_PRIME_RENDER_OFFLOAD=1 ./my-vulkan-app

# OpenGL applications
__NV_PRIME_RENDER_OFFLOAD=1 __GLX_VENDOR_LIBRARY_NAME=nvidia ./my-opengl-app
```

Applications must use [GLVND](https://gitlab.freedesktop.org/glvnd/libglvnd) to take advantage of this feature.

**Runtime Power Management:**
GPU support for run-time power management is required for the device to enter a low power state when not used. Only Turing cards and newer fully implement this functionality.

For `hybrid` and `compute` modes this fork writes
`options nvidia NVreg_DynamicPowerManagement=0x02` (fine-grained runtime D3) to
`/etc/modprobe.d/system76-power.conf`; `compute` additionally keeps the
`nvidia-drm`/`nvidia-modeset` blacklists so the dGPU never joins the display
pipeline.

```bash
# Check if your GPU supports runtime PM
cat /sys/bus/pci/devices/0000:01:00.0/device
# 0x1f15

jq '.chips[] | select(.devid=="0x1F15")' < /usr/share/doc/nvidia-driver-460/supported-gpus.json
# Look for "runtimepm" in features
```

### Compute

The integrated graphics controller is used exclusively for rendering. The dGPU is made available as a compute node.

- Useful for CUDA/OpenCL workloads without display overhead
- Lower power consumption than full NVIDIA mode

---

## Power Profiles

> AMD power limits (RyzenAdj) are applied best effort: if `ryzenadj` is missing,
> the SMU is unsupported, or PCI config space is write-protected, a warning is
> logged and the rest of the profile still applies. The limits below are tuned
> for HX-class Ryzen packages (55 W sustained); scale down for U-series parts.

Device-level policy (USB autosuspend, HDA power-save, Wi-Fi power-save, PCI
runtime PM, Bluetooth blocking) is configurable per profile through the
`[usb] [audio] [wifi] [pci] [radio]` sections — see [Configuration](#configuration).
Run `system76-power doctor` to verify what actually took effect.

A profile switch applies every setting it can. If the kernel rejects some of
them (for example a CPU governor, EPP, frequency limit or boost write), the
switch reports those errors instead of claiming success. The profile is still
set as the active one.

### CPU Frequency Policy

Which governor is used depends on the CPU scaling driver. The daemon tries the
governors in the order shown and keeps the first one the kernel accepts. A
governor that is built as a kernel module is loaded when its name is written.

| Driver | Battery | Balanced | Performance |
|--------|---------|----------|-------------|
| `amd-pstate-epp`, `intel_pstate` (active mode) | `powersave` + EPP | `powersave` + EPP | `performance` |
| `amd-pstate` (passive/guided mode) | `conservative`, `schedutil`, `ondemand` | `ondemand`, `schedutil`, `conservative` | `performance` |
| others (`acpi-cpufreq`, `intel_cpufreq`, …) | `conservative`, `schedutil`, `ondemand` | `schedutil`, `ondemand`, `conservative` | `performance` |

Good to know:

- `powersave` means two different things. On the active-mode drivers it still
  scales with load. On every other driver it locks the CPU at its lowest
  frequency, so the daemon never uses it there.
- EPP (`energy_performance_preference`) is set on `amd-pstate-epp`. You can
  choose the battery value with `[cpu] battery_epp`.
- The frequency cap is calculated while turbo/boost is allowed. When you leave
  the Battery profile, you get the full turbo range back.

### Battery

Optimized for maximum battery life:

- Dirty writeback increased to 30s
- CPU frequency capped at 60% (~2.7GHz typical)
- Intel P-State: `max_perf_pct=60`, `no_turbo=true`
- CPU boost disabled
- PCIe ASPM set to `powersupersave`
- Screen brightness reduced
- Keyboard backlight off
- **AMD (RyzenAdj):** STAPM=12W, Fast=18W, Slow=10W, Tctl=60°C

### Balanced

Good balance of performance and efficiency:

- Dirty writeback at 15s
- Laptop mode enabled in kernel
- SCSI/SATA link time power management enabled
- Intel P-State values optimized
- PCIe ASPM set to `default`
- **AMD (RyzenAdj):** STAPM=55W, Fast=80W, Slow=80W, Tctl=95°C (HX-class package)

### Performance

Maximum performance:

- Dirty writeback reduced to 10s
- ACPI Platform profile used if supported
- PCIe ASPM set to `default`
- I2C runtime PM disabled (lowest latency)
- **AMD (RyzenAdj):** STAPM=55W, Fast=80W, Slow=80W, Tctl=95°C (explicit limits, not `--max-performance`)

---

## Configuration

Configuration file: `/etc/system76-power.conf`

Reload the configuration without restarting the daemon:

```bash
sudo kill -HUP $(pidof system76-power)
```

On `SIGHUP` the file is re-read and the active profile is re-applied immediately,
so changes to any section below take effect at once.

### Full Configuration Reference

```ini
################################################################################
# System76 Power Configuration
################################################################################

#-------------------------------------------------------------------------------
# Auto-Switch: Automatic profile switching based on AC power state
#-------------------------------------------------------------------------------
[auto_switch]
# Enable automatic profile switching when AC adapter is plugged/unplugged
# When enabled:
#   - AC connected  → Balanced profile
#   - AC disconnected → Battery profile
# A manual profile change lasts until the next plug/unplug, then auto-switching resumes
enabled = true


#-------------------------------------------------------------------------------
# Refresh Rate: Per-profile display refresh rate settings
#-------------------------------------------------------------------------------
[refresh_rate]
# Enable profile-based refresh rate switching
# Changes refresh rate when power profile changes (manual or auto)
enabled = true

# Refresh rates in Hz for each profile
battery = 60
balanced = 60
performance = 165


#-------------------------------------------------------------------------------
# Display Modes: AC-based resolution and refresh rate switching
#-------------------------------------------------------------------------------
[display_modes]
# Enable AC-based display mode switching
# Changes both resolution AND refresh rate on AC plug/unplug
# NOTE: If enabled, this takes priority over [refresh_rate] for AC events
enabled = false

# METHOD 1: Resolution + Refresh Rate (auto-discovers best matching mode)
ac_resolution = "2560x1440"
ac_refresh_rate = 165
battery_resolution = "1920x1080"
battery_refresh_rate = 60

# METHOD 2: Explicit mode strings (takes priority over METHOD 1)
# Get mode strings from: gnome-randr query | grep eDP
# ac_mode = "2560x1440@165.001+vrr"
# battery_mode = "1920x1080@60.002"


#-------------------------------------------------------------------------------
# Profile: Battery-profile display dimming
#-------------------------------------------------------------------------------
[profile]
# Dim the screen and turn off the keyboard backlight when the BATTERY profile is
# applied (opt-in; other profiles never touch brightness)
dim_on_battery = false


#-------------------------------------------------------------------------------
# USB: Device autosuspend
#-------------------------------------------------------------------------------
[usb]
# Autosuspend USB devices under battery/balanced (minus blacklists);
# performance always sets `on`
autosuspend = true

# Interface drivers never autosuspended (space-separated)
blacklist_drivers = "usblp"

# Devices never autosuspended, as lowercase `vid:pid` (space-separated)
blacklist = ""


#-------------------------------------------------------------------------------
# Audio: HDA power saving
#-------------------------------------------------------------------------------
[audio]
# Enable HDA controller/device power-save on battery/balanced, clear it for
# performance
power_save = true


#-------------------------------------------------------------------------------
# Wi-Fi: Radio power saving
#-------------------------------------------------------------------------------
[wifi]
# Enable `iw` power-save on battery, disable it for balanced/performance
power_save = true


#-------------------------------------------------------------------------------
# PCI: Runtime power management
#-------------------------------------------------------------------------------
[pci]
# Enable runtime PM on battery/balanced, disable it for performance
runtime_pm = true

# Drivers never touched (space-separated)
blacklist_drivers = "amdgpu nvidia nouveau radeon"


#-------------------------------------------------------------------------------
# Radio: Bluetooth on battery
#-------------------------------------------------------------------------------
[radio]
# Soft-block Bluetooth while on battery (never unblocked automatically)
bluetooth_off_on_battery = false


#-------------------------------------------------------------------------------
# CPU: AMD SMU limits and energy preference
#-------------------------------------------------------------------------------
[cpu]
# AMD SMU limits in milliwatts, applied through `ryzenadj` (best effort).
# Defaults suit an HX-class package (55W sustained); scale down for U-series.
battery_stapm_mw = 12000
battery_fast_mw = 18000
battery_slow_mw = 10000
battery_tctl_c = 60
ac_stapm_mw = 55000
ac_fast_mw = 80000
ac_slow_mw = 80000
ac_tctl_c = 95

# `energy_performance_preference` for the battery profile on `amd-pstate-epp`
battery_epp = "power"
```

### Example Configurations

#### Gaming Laptop (High Refresh Display)

```ini
[auto_switch]
enabled = true

[refresh_rate]
enabled = true
battery = 60
balanced = 120
performance = 165

[display_modes]
enabled = false
```

#### Productivity Focus (Resolution Priority)

```ini
[auto_switch]
enabled = true

[refresh_rate]
enabled = false

[display_modes]
enabled = true
ac_resolution = "2560x1440"
ac_refresh_rate = 60
battery_resolution = "1920x1080"
battery_refresh_rate = 60
```

#### Maximum Battery Life

```ini
[auto_switch]
enabled = true

[refresh_rate]
enabled = true
battery = 48        # Use lowest available
balanced = 60
performance = 60    # Don't increase for performance

[display_modes]
enabled = true
ac_resolution = "2560x1440"
ac_refresh_rate = 60
battery_resolution = "1280x720"
battery_refresh_rate = 48
```

---

## Charge Thresholds

Limit battery charging to extend battery lifespan. The mechanism is detected at
runtime, so no firmware-specific configuration is needed:

| Mechanism | Detection | Behaviour |
|-----------|-----------|-----------|
| Generic sysfs pair | `BAT*/charge_control_end_threshold` (start optional) | Writes the requested `(start, end)`; end-only platforms report `start = 0` |
| Lenovo conservation mode | `ideapad_acpi/*/conservation_mode` | `1` (charge to ~60%) when `end <= 70`, else `0` (full charge); reported as `(50,60)` / `(90,100)` |
| Unsupported | neither present | The D-Bus call returns an error |

```bash
# Query current thresholds (shows the matching profile, if any)
system76-power charge-thresholds

# Apply a built-in profile
system76-power charge-thresholds --profile max_lifespan
system76-power charge-thresholds --profile balanced
system76-power charge-thresholds --profile full_charge

# Or set explicit start/end values
system76-power charge-thresholds 50 60

# List the built-in profiles
system76-power charge-thresholds --list-profiles
```

Built-in profiles: `full_charge` (90–100%), `balanced` (86–90%), `max_lifespan`
(50–60%).

Reading the thresholds needs no special rights. Changing them needs an
administrator (see [Authorization](#authorization)).

While it updates the thresholds, the daemon briefly sets the end threshold to
100%. If the firmware then rejects one of your values, the daemon puts the
previous thresholds back, so the battery is not left charging to 100%.

---

## Authorization

The daemon runs as root, and every local user can reach it over the system
D-Bus. Some requests can disturb other users or the hardware, so the daemon asks
**polkit** whether the caller is allowed. It checks the process that made the
request. Root is always allowed.

| polkit action (`com.system76.powerdaemon.*`) | D-Bus methods | Logged in at the machine | SSH or inactive session |
|---|---|---|---|
| `set-graphics` | `SetGraphics`, `SetGraphicsRuntime`, `SetGraphicsPower`, `AutoGraphicsPower` | allowed | administrator password |
| `set-charge-thresholds` | `SetChargeThresholds` | administrator password | administrator password |

Things to know:

- **No password prompt available?** On a TTY or over SSH there is no polkit
  agent to ask you. Use `sudo`.
- **Choosing a power profile and all queries are open to every local user**,
  the same as with `power-profiles-daemon`.
- **You can change the defaults.** They are in
  `/usr/share/polkit-1/actions/com.system76.PowerDaemon.policy`. Override them
  with a rule in `/etc/polkit-1/rules.d/`. This example asks for a password for
  every graphics change:

```js
polkit.addRule(function(action, subject) {
    if (action.id == "com.system76.powerdaemon.set-graphics") {
        return polkit.Result.AUTH_ADMIN;
    }
});
```

### Profile Holds

A program can ask the daemon to keep a profile for as long as it runs. This is
`HoldProfile` on `org.freedesktop.UPower.PowerProfiles`, used for example by
`powerprofilesctl launch`. A hold belongs to the D-Bus connection that asked for it:

- When that program leaves the bus (it exits or crashes), its holds are released.
- Only the program that took a hold can release it.
- There are limits: 16 holds per program, 256 in total, and 256 bytes each for
  the reason and the application id.

---

## CLI Reference

### Power Profiles

```bash
# Get current profile
system76-power profile

# Set profile
system76-power profile battery
system76-power profile balanced
system76-power profile performance
```

### Doctor

Check that the configured power settings are really in effect. `doctor` only
reads; it changes nothing and needs no root.

Each setting gets one of three results:

- `OK` — the setting is in effect.
- `DRIFT` — it is configured, but not in effect.
- `SKIP` — it cannot be checked on this system.

The exit code is `1` if at least one setting drifted.

```bash
system76-power doctor
```

```
Active profile: Battery (reported by the power daemon)
OK     ACPI platform profile: low-power (expected low-power)
DRIFT  CPU boost: 1 (expected 0)
SKIP   SMU/ryzenadj limits: requires root to read the SMU table
2 OK, 1 DRIFT, 1 SKIP
```

`doctor` asks the running daemon which profile is active. Only the daemon knows
if you picked a profile by hand.

If the daemon does not answer within two seconds (for example because it is
stopped), `doctor` still works. It then estimates the profile from
`/sys/firmware/acpi/platform_profile`, or, without platform-profile support,
from the power supply state when `[auto_switch]` is enabled. The first line of
the report tells you (`daemon did not answer; estimated from …`). If the profile
cannot be determined, the settings that depend on it report `SKIP`.

### Graphics

```bash
# Get current graphics mode
system76-power graphics

# Set graphics mode (reboot required)
system76-power graphics integrated
system76-power graphics hybrid
system76-power graphics nvidia
system76-power graphics compute

# Runtime graphics switching (no reboot)
sudo system76-power graphics runtime integrated
sudo system76-power graphics runtime hybrid
sudo system76-power graphics runtime compute

# Wait for switch completion
sudo system76-power graphics runtime hybrid --wait

# Check runtime graphics switch status
system76-power graphics runtime --status

# Check switchable graphics capability
system76-power graphics switchable

# Query or set discrete GPU power (off is refused unless it is safe)
system76-power graphics power
system76-power graphics power auto
```

You only need `sudo` over SSH or from another session. See
[Authorization](#authorization).

### Daemon

```bash
# Start daemon
sudo system76-power daemon

# Start daemon with verbose logging
sudo system76-power daemon --verbose
```

---

## Desktop Environment Compatibility

| Environment | Profile Switching | Display Modes | Runtime GPU | Notes |
|-------------|-------------------|---------------|-------------|-------|
| GNOME Wayland | ✅ | ✅ | ✅ | Requires `gnome-randr` |
| GNOME X11 | ✅ | ✅ | ✅ | Uses `xrandr` |
| KDE Plasma Wayland | ✅ | ✅ | ✅ | Uses `kscreen-doctor` |
| KDE Plasma X11 | ✅ | ✅ | ✅ | Uses `xrandr` |
| XFCE | ✅ | ✅ | ✅ | Uses `xrandr` |
| MATE | ✅ | ✅ | ✅ | Uses `xrandr` |
| Sway / wlroots | ✅ | ✅ | ✅ | Uses `wlr-randr` |
| Hyprland | ✅ | ✅ | ✅ | Uses `hyprctl` |

### Required Tools

| Backend | Tool | Installation |
|---------|------|--------------|
| GNOME Wayland | `gnome-randr` | `pip install gnome-randr` or system package |
| KDE Wayland | `kscreen-doctor` | Included with KDE Plasma |
| X11 | `xrandr` | Included with X.Org |
| Hyprland | `hyprctl` | Included with Hyprland |
| Sway / wlroots | `wlr-randr` | System package |

---

## Troubleshooting

### Display mode switching not working

1. **Check if the daemon is detecting your display server:**
   ```bash
   journalctl -u system76-power -f
   # Look for "Detected display server: GnomeWayland" or similar
   ```

2. **Verify the backend tool is available:**
   ```bash
   # GNOME
   which gnome-randr
   gnome-randr query
   
   # KDE
   which kscreen-doctor
   kscreen-doctor --outputs
   
   # X11
   xrandr --query
   ```

3. **Check available modes for your display:**
   ```bash
   # GNOME
   gnome-randr query | grep -A 50 eDP
   
   # KDE
   kscreen-doctor --outputs | grep -A 20 eDP
   
   # X11
   xrandr | grep -A 20 eDP
   ```

### Auto-switching not working

1. **Verify AC adapter detection:**
   ```bash
   cat /sys/class/power_supply/*/online
   # Should show 1 (plugged) or 0 (unplugged)
   ```

2. **Check daemon logs:**
   ```bash
   journalctl -u system76-power -f
   # Plug/unplug AC adapter and watch for events
   ```

3. **Verify configuration:**
   ```bash
   cat /etc/system76-power.conf
   # Ensure [auto_switch] enabled = true
   ```

### "not authorized" / "AccessDenied" errors

Graphics changes and charge-threshold changes are checked by polkit (see
[Authorization](#authorization)).

- Over SSH, on a TTY, or anywhere without a polkit agent: run the command with `sudo`.
- If it also fails on your desktop, check that the policy file is installed
  (`sudo make install` installs it) and that polkit is running:

```bash
pkaction --action-id com.system76.powerdaemon.set-graphics --verbose
```

### Runtime GPU switching fails

1. **Check for processes using NVIDIA:**
   ```bash
   fuser -v /dev/nvidia*
   lsof /dev/nvidia*
   ```

2. **Try switching from a TTY:**
   ```bash
   # Press Ctrl+Alt+F3 to switch to TTY3
   sudo system76-power graphics runtime integrated
   ```

3. **Check kernel module status:**
   ```bash
   lsmod | grep -E "nvidia|nouveau"
   ```

4. **"cannot tell whether a display is connected to the discrete GPU":**
   the daemon could not read a connector under `/sys/class/drm`, or could not
   tell which GPU drives it. It refused the switch so that it would not remove
   the GPU that drives your screen. The message names the path. Check that path
   and the kernel log.

### `graphics power off` is refused

The dGPU is only powered off when nothing can be using it: integrated mode, no
display on its connectors, no process holding it. Switch to integrated graphics
first:

```bash
system76-power graphics runtime integrated
```

### Collecting diagnostics

```bash
./gpu-perf-diagnostic.sh [output-file]
```

The output file must not exist yet. The script creates it itself and refuses a
path that already exists, including a symlink. This makes it safe to run with
`sudo` in a directory that other users can write to.

### AMD P-State not working correctly

1. **Verify driver:**
   ```bash
   cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_driver
   # Should show amd-pstate or amd-pstate-epp
   ```

2. **Check frequency limits:**
   ```bash
   cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_min_freq
   cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_max_freq
   ```

---

## Hotplug Detection

The D-Bus signal `HotPlugDetect` is sent when a display is plugged into a port connected to the dGPU. If in integrated or compute mode, the [GNOME extension](https://github.com/pop-os/gnome-shell-extension-system76-power) will prompt to switch to hybrid mode so the display can be used.

### Adding Hotplug Detection

#### Intel-based Systems

The GPIO (sideband) port and pins for the display ports can be determined with the schematics and output of [coreboot-collector](https://github.com/system76/coreboot-collector). The schematics will indicate which GPIOs are display ports (`*_HPD`). The corresponding `GPP_*` entry in `coreboot-collector.txt` will have the port/pin tuple.

##### Muxed DisplayPort

Some models have muxed DisplayPort output from mDP and USB-C. These units have a separate data switch pin that is used to determine which output is used.

#### AMD-based Systems

A MMIO region for FCH GPIO controls is used to detect external display plug events. Display ports use `*_HPD` as Intel systems, but may not map to a literal GPIO (e.g., `HDMI_HPD` maps to `DP3_HPD` on kudu6). Generating a diff from coreboot-collector in NVIDIA mode before and after plugging in a display should provide the GPIO number.

---

## Building from Source

```bash
# Install Rust toolchain
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# Clone repository
git clone https://github.com/AshkanRkmd/system76-power.git
cd system76-power

# Build
cargo build --release

# Install
sudo make install

# Optionally install the sample configuration (never done by `make install`,
# so upgrades cannot overwrite an existing /etc/system76-power.conf)
sudo make install-config

# Enable and start service
sudo systemctl enable --now system76-power
```

### Development Environment (Nix)

```bash
# Using devenv
direnv allow
devenv up

# Or manually
nix develop
```

---

## License

GPL-3.0-only

## Original Project

This is a fork of [pop-os/system76-power](https://github.com/pop-os/system76-power) with additional features by scarlet_bean.

## Contributing

Contributions are welcome! Please ensure:
1. Code compiles with `cargo check`
2. Format with `cargo fmt`
3. No new clippy warnings with `cargo clippy`
