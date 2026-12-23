<p align="center">
  <img src="assets/icons/tupaicons/scalable/apps-color/delima-logo.svg" width="96" alt="DELIMA logo">
</p>

# DELIMA (DE5)

DELIMA is a Wayland desktop environment I build and use every day. I use it for work, writing code, and gaming. It’s built in Rust, with a GTK4 toolkit called [Tupai](crates/tupai) that gives the desktop and its apps a shared look.

## What’s inside

- A Wayland compositor, desktop shell, workspace overview, and login greeter
- A built-in Waydroid keymapper for playing Android games with a mouse and keyboard
- Library for installing, updating and removing Flatpak apps and system packages
- A screen recorder, file manager, terminal, system monitor, and apps such as Paint and Notes
- The [Tupaicons](assets/icons/tupaicons) icon theme and [Sleepy Fox](assets/sounds/sleepy-fox) sound theme

## Project status

DELIMA is my daily desktop and a long-term work in progress. I develop and test it primarily on Arch-based systems. I expect it can be adapted to other Linux distributions as packaging and dependencies are worked out.

## Try it on Arch Linux

With Rust 1.92 or newer and the Arch build tools installed on an x86-64 system, run this from the root of the checkout:

```sh
cargo fetch --locked
cd packaging/arch
makepkg -s -p PKGBUILD.local
```

This builds a local package. Read the [Arch packaging guide](packaging/arch/README.md) before installing. DELIMA ships its own keyring, and the package conflicts with `gnome-keyring`.

## Feedback and contributions

Bug reports and pull requests are welcome. For a bug, include the DELIMA commit or package build, your distro and GPU, and the steps to reproduce it. If you’re interested in capture performance, see the [Waydroid and ScreenCast testing guide](crates/delima-compositor/WAYDROID.md).

I use AI to help write and review code. I lead the project’s planning and design and test DELIMA on my own machine.

## License

DELIMA’s source code is available under either the [MIT License](LICENSE-MIT) or the [Apache License 2.0](LICENSE-APACHE), at your choice.
