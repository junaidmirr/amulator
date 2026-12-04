# Device Profiles

Amulator device profiles (`profiles.toml` under `~/Library/Application Support/Amulator/profiles.toml`) configure the **reported identity and screen geometry** of an Android guest:

- **Screen:** `video=WxH` on the kernel command line and `ro.sf.lcd_density=<dpi>` in `default.prop` / `/system/build.prop`.
- **Reported Identity:** `ro.product.manufacturer`, `ro.product.brand`, `ro.product.model`, `ro.product.device`, and `ro.product.name` injected via the `initrd.img` `AMULATOR_*` hook before `switch_root`.

**What a profile does NOT change:** A profile changes reported Android properties and display size/DPI only — it does **not** emulate vendor-specific hardware, sensors, cameras, or SoCs.

## Launcher (`amulator-manager`)

- Devices: ![Devices](img/devices.png)
- New Device Wizard: ![Wizard](img/wizard.png)
- Images: ![Images](img/images.png)
- Settings: ![Settings](img/settings.png)
- Doctor: ![Doctor](img/doctor.png)
- Logs: ![Logs](img/logs.png)
