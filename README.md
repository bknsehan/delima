<p align="center">
  <img src="assets/icons/tupaicons/scalable/apps-color/delima-logo.svg" width="96" alt="DELIMA logo">
</p>

# DELIMA (DE5)

DELIMA is a Wayland desktop environment built to be simple, ready to use out of the box, and visually cohesive. Written in Rust on top of the [Tupai](crates/tupai) GTK4 toolkit, it provides a complete desktop experience for everyday work without requiring heavy manual setup.

## Goals

- **Simple**: Clear defaults, focused tools, and settings that stay easy to understand.
- **Ready**: Core desktop components, session services, and everyday apps shipped together as one coherent setup.
- **Good-looking**: A unified visual language across the shell, panel, icons, sound cues, and applications via Tupai.

## What’s inside

- A Wayland compositor, desktop shell, workspace overview, and login greeter
- A built-in Waydroid keymapper for playing Android games with a mouse and keyboard
- A screen recorder, file manager, terminal, system monitor, and everyday apps
- The [Tupaicons](assets/icons/tupaicons) icon theme and [Sleepy Fox](assets/sounds/sleepy-fox) sound theme

## Project status

DELIMA is under active development. It is currently packaged and tested primarily on Arch-based Linux distributions, with broader distribution support and quality-of-life refinements planned over time.

## Try it on Arch Linux

With Rust 1.92 or newer and the Arch build tools installed on an x86-64 system, run this from the root of the checkout:

```sh
cargo fetch --locked
cd packaging/arch
makepkg -s -p PKGBUILD.local
```

This builds a local package. Read the [Arch packaging guide](packaging/arch/README.md) before installing. DELIMA ships its own keyring, and the package conflicts with `gnome-keyring`.

## Feedback and contributions

Bug reports and pull requests are welcome. For a bug, include the DELIMA commit or package build, your distro and GPU, and the steps to reproduce it. For capture performance testing, see the [Waydroid and ScreenCast testing guide](crates/delima-compositor/WAYDROID.md).

## License

DELIMA’s source code is available under either the [MIT License](LICENSE-MIT) or the [Apache License 2.0](LICENSE-APACHE), at your choice.
