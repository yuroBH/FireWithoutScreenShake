# Fire without screen shake — User Guide

**English** | [简体中文](README_zh.md)

**Author: yuroBH**

**Version 1.0.4**: rewrote the feature implementation logic. It can be loaded from the built-in `mods\` directory of launchers such as Darner and LMB. If you are using another launcher, please test it at your own risk; if you run into problems, ask an AI assistant for help.

This mod removes screen shake, reticle shake, reticle bloom, and bullet spread when firing. It loads through the launcher's built-in `mods\` directory and does not depend on any other mod files.

The in-game menu and startup prompt automatically switch between Chinese and English based on the Windows display language: Chinese on Chinese systems, English on other systems.

## Features

The mod has only 3 main modules, with no hidden advanced sub-options. All three modules are enabled by default and can be toggled individually.

| Module | Effect |
|--------|--------|
| **1. Super Accuracy** | No muzzle climb during sustained fire; the HUD reticle stays at its minimum size and does not bloom; bullets follow the unspread reticle point instead of scattering randomly. |
| **2. No Screen Shake** | Removes firing camera kick, camera sway, and camera shake modifiers, and keeps FOV stable while firing, reducing screen movement and slight recoil climb. |
| **3. No Reticle Shake** | Zeroes out the HUD reticle's X/Y sway so it no longer bounces left/right or up/down during sustained fire. |

Additional notes:

- Module 2's camera hooks use caching and raw memory reads/writes instead of running `VirtualQuery` every frame; in normal use this module does not cause extra frame drops.
- In vehicle/turret mode, camera logic that could interfere with turret turning is skipped automatically to keep turn sensitivity normal; firing spread and reticle sway fixes still apply.
- Module 3 only handles the HUD reticle's own sway and does not change reticle bloom range. Enable Module 1 if you want the reticle to stop expanding.

## Installation

1. Completely exit the game (including the launcher and `larp.exe`).
2. Extract the archive and copy the following two files into the launcher's `mods` directory:

   ```text
   FireWithoutScreenShake.dll
   FireWithoutScreenShake.ini
   ```

3. Launch the game. On first run, the mod automatically creates `FireWithoutScreenShake.log` in the `mods\` directory.
4. Once you are in the game world, a startup prompt appears once at the top of the screen for about 8 seconds:

   > **Fire without screen shake enabled · Author: yuroBH**\
   > **Press Space + T to open the mod menu**

The prompt is shown only once per game launch. On Chinese systems, the prompt is displayed in Chinese.

## In-game Controls

| Key | Action |
|-----|--------|
| **Space + T** (hold both) | Open / close the mod menu |
| **↑ / ↓** | Select a module |
| **← / →** or **Enter** | Toggle the selected module |
| **1 / 2 / 3** | Quickly toggle the corresponding module |
| **Esc** | Close the menu |

The menu shows whether each module is currently ON or OFF. Changes are saved immediately to `FireWithoutScreenShake.ini` in the same directory; no manual save is needed, and the settings are loaded automatically on the next launch.

## Configuration File

The configuration file is `mods\FireWithoutScreenShake.ini`:

```ini
[modules]
; 1. Super Accuracy (no recoil climb / no reticle bloom / no bullet spread)
recoil_spread=true
; 2. No Screen Shake (no camera sway / stable FOV)
screen_shake=true
; 3. No Reticle Shake (no HUD reticle sway)
reticle_shake=true
```

- `true` means ON, `false` means OFF.
- All three keys can be freely changed to `true` or `false`, or toggled from the in-game menu.
- If the configuration file is missing, the mod automatically generates a default config with all three modules enabled. The generated comments use the system language.

## Notes

1. **Works alongside vanilla Menyoo**: This mod can be used together with vanilla Menyoo DX12 4.3.2. Menyoo opens with `F7` by default and this mod uses `Space + T`, so they do not conflict.
2. **Overlapping features**: Menyoo's built-in `no_recoil_perfect_acc` partially overlaps with Module 1 of this mod. They have been tested together; if the combined effect feels unnatural, disable it in Menyoo or turn off the corresponding module here.
3. **Single-player / offline use only**: Do not use this in online or competitive environments. Back up your saves and `mods\` directory before using third-party mods; you use this mod at your own risk.
4. **If the menu does not open**: Make sure the game window is in the foreground, then hold `Space + T` together for about 0.2 seconds. If it still does not work, check `mods\FireWithoutScreenShake.log` for hook installation failures.
5. **Uninstall**: Exit the game and delete `mods\FireWithoutScreenShake.dll`, `FireWithoutScreenShake.ini`, and `FireWithoutScreenShake.log`. No game files are modified.

## Files

| File | Description |
|------|-------------|
| `FireWithoutScreenShake.dll` | Main mod binary; place it in `mods\` |
| `FireWithoutScreenShake.ini` | Module toggle config; can be copied in during installation or generated automatically by the mod |
| `FireWithoutScreenShake.log` | Runtime log, generated on first launch, useful for troubleshooting |
| `README.md` | English guide (this file) |
| `README_zh.md` | Chinese guide |
| `SHA256SUMS.txt` | SHA256 checksums of released files |

## Sharing and Credits

Feel free to share this mod as-is. Please credit **yuroBH** when redistributing. Do not reupload it as your own work or sell it commercially.
