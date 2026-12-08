# Accessibility

sjurygg must work for people who use a keyboard only or a screen reader. Requirement REQ-L10N-010 in
[REQUIREMENTS.md](REQUIREMENTS.md#13-languages-and-accessibility) sets this goal: every control in the windows and
dialogs works with the keyboard and has an accessible name.

## Supported environments

| Desktop | User interface | Accessibility interface |
|---|---|---|
| GNOME and other GTK desktops | `sjurygg-gtk` (GTK 4, libadwaita) | AT-SPI |
| KDE Plasma | `sjurygg-qt` (Qt 6, Kirigami) | AT-SPI |

The file-manager menus ("Cast to device") are menus of the file manager. Their accessibility comes from the file
manager.

The user text is in English, German and Traditional Chinese (zh-TW).

## Status and known limits

- `tests/a11y/run.sh` walks the GTK windows through AT-SPI. It checks that each control has a name and that the Tab
  order reaches each control.
- The manual test with the Orca screen reader (MV-L10N-010) is not done yet.
- The Qt windows have no automatic accessibility check yet.
- Windows: the accessibility of the Windows user interface is not tested.

## Report a barrier

Open an [issue](https://github.com/wireless-cable/sjurygg-cast/issues/new/choose) with the bug form, and add the label
`accessibility`. Tell us the desktop, the assistive technology and its version, and the window or control that has
the problem.
