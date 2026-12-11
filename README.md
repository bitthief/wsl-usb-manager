<div align="center">
    <img width="20%" src="resources/wsl-usb-manager.png"/>
</div>


# WSL USB Manager

A fast and light GUI for [`usbipd-win`](https://github.com/dorssel/usbipd-win).
Manage connecting USB devices to WSL with an intuitive UI.

<div align="center">
    <img src="img/connected_devices.png"/>
</div>


## Features

- Bind and unbind USB devices
- Attach and detach USB devices to WSL
- Manage persisted devices
- Tray icon for quick access, minimizes to tray on close
- Auto-attach profiles
    - Uses `usbipd attach --auto-attach` behind the scenes
    - Requires devices to be bound first
    - Auto-attach profiles are reset every time the application is restarted
- Lightweight:
    - Fast startup times (less than 1 second)
    - Low memory usage (less than 3 MB)
    - Small binary size (less than 1 MB)


## Owner menu (this fork)

For a machine where an external engine (a service running as SYSTEM) decides which client - a VM, a sandbox, the host
itself - holds a device such as a security key, start the tool with:

```
wsl-usb-manager.exe --minimized --owner-dir <folder> [--owner-vid 1050]
```

The tray menu then gets an **Owner** entry: `auto`, `host` and every client listed in `<folder>\usbip-clients.json`
(a client whose backend is `none` is shown but cannot be chosen). Choosing one rewrites `<folder>\usbip-owner.json`
in place - the file must exist and the account needs write access to it; the tool never creates it. Below the choices the
menu shows what the engine reports in `<folder>\usbip-status.json`: the requested and applied owner, the route, any
error, a pending request, a stale status (not rewritten for 150 s) and who is attached. The check mark is the request;
what the engine has applied is the `Applied` line.

While `--owner-dir` is given, devices of that vendor (`--owner-vid`, default `1050`) are the engine's (`--owner-dir` takes an absolute path): this tool's own
bind, unbind, attach, detach and auto-attach are disabled for them, and auto-attach by port is off (it would take the
device when plugged into that port). Without `--owner-dir` the tool behaves as upstream.

Unelevated (Medium integrity, as from a Startup shortcut) no action is disabled for that reason: the Owner choices write
the owner file without elevation, and each action that needs administrator rights runs one elevated `usbipd` call (a
UAC prompt, marked with the shield) while the tray stays unelevated - Bind, Unbind, Attach of an unbound device, Delete
in the Persisted tab, and adding or removing an auto-attach profile by port (its AutoBind policy) or by device for an
unbound device. Attach and detach of a bound device need no prompt. Cancelling a prompt changes nothing (if it was the
cleanup of a failed port profile, the message names the AutoBind policy left in place). Started elevated, the tool runs
`usbipd` directly, as before. Either way only usbipd-win's own `usbipd.exe` under Program Files is run, never a
`usbipd` found in the current folder or PATH.

## Installation

> [!IMPORTANT]  
> `usbipd-win` version **4.0.0** or newer is strongly recommended for this software to work properly.
> Older versions have not been tested and may not work.

This software requires Microsoft Windows 10 (64-bit only), version 1809 or newer.

Download the latest release from the [releases page](https://github.com/lynxnb/wsl-usb-manager/releases).
Run the executable to start the application.


## Roadmap

- [x] Auto-attach profiles
    - [x] UI dialog for creating and editing profiles
    - [x] Background service for auto-attaching devices
- [ ] Provide an installer and add to `winget`
    - [ ] Option to start minimized to tray icon
    - [ ] Option to setup logon startup to tray icon


## Support

If you encounter any issues, please open a [GitHub issue](https://github.com/lynxnb/wsl-usb-manager/issues).


## Building from source

Please refer to the [building instructions](BUILDING.md) for detailed instructions on how to build the project. Cross-compilation from Linux is supported.


## Screenshots

<div align="left">
    <img width="49%" src="img/connected_devices.png"/> <img width="49%" src="img/persisted_devices.png"/>
    <img width="49%" src="img/auto_attach.png"/> <img width="49%" align="top" src="img/device_context_menu.png"/>
</div>
