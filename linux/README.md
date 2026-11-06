# JayNotes on Linux (Arch)

Everything needed to build JayNotes on Arch and get it into the application
menu. Two install routes — pick one.

## 0. System dependencies (once)

```bash
sudo pacman -S --needed base-devel pkgconf rust nodejs npm webkit2gtk-4.1 gtk3 libsoup3
```

Tauri v2 renders through WebKitGTK, so `webkit2gtk-4.1` is the hard requirement
(note the `-4.1`, not the older `-4.0`). `librsvg` and `patchelf` are only needed
if you also want AppImage/deb bundles.

## Route A — pacman-managed (recommended on Arch)

Builds and installs as a real package, so removal is clean and pacman tracks the
files.

```bash
cd linux && makepkg -si
```

Remove with:

```bash
sudo pacman -R jaynotes
```

## Route B — plain scripts

```bash
./linux/build.sh                 # -> src-tauri/target/release/jaynotes
./linux/install.sh               # system-wide, /usr/local  (asks for sudo)
./linux/install.sh --user        # per-user, ~/.local       (no root)
```

Remove with `./linux/uninstall.sh` (add `--user` if you installed that way).

## How the menu entry works

A launcher menu is just a scan of `share/applications/*.desktop` across
`$XDG_DATA_DIRS`, so an app "shows up in the menu" once three files are in place:

| what | where (system) | where (`--user`) |
| --- | --- | --- |
| binary | `/usr/local/bin/jaynotes` | `~/.local/bin/jaynotes` |
| icons | `/usr/local/share/icons/hicolor/<size>/apps/jaynotes.png` | `~/.local/share/icons/hicolor/…` |
| desktop entry | `/usr/local/share/applications/jaynotes.desktop` | `~/.local/share/applications/…` |

`jaynotes.desktop.in` is the template; the installer substitutes the absolute
`Exec` path and the GTK window class. The icon is referenced by *name*
(`Icon=jaynotes`), which is why the PNGs have to land in the hicolor theme at
matching sizes — that is also what gives the window a proper taskbar icon rather
than a generic placeholder.

After installing, the scripts run `update-desktop-database` and
`gtk-update-icon-cache` so the entry appears without logging out. If your
launcher still doesn't list it, it is caching: restart the launcher
(on Hyprland/Omarchy, `walker`/`rofi` re-scan on next open; `uwsm` sessions may
need a re-login to pick up a *newly created* `~/.local/share/applications`).

Verify the entry is well-formed:

```bash
desktop-file-validate ~/.local/share/applications/jaynotes.desktop
```

## Notes on this build

- **`node_modules` is per-platform.** `esbuild`, `rollup` and `@tauri-apps/cli`
  all ship native binaries. If the repo was synced from macOS, `npm ci` is
  required before building or you get `tauri: command not found`.
- **`rclone-crypt` is a path dependency.** The default feature set includes
  `provider-encrypted-files`, which needs a `RcloneCryptRustLib` checkout beside
  this repo (see `src-tauri/Cargo.toml`). Without it, build a reduced set:
  ```bash
  ./linux/build.sh --no-default-features --features provider-encrypted-db,provider-tinylord
  ```
- **User data** lives in `~/.local/share/biz.tudisco.jaynotes` (vault settings,
  search indexes) and `~/.config/biz.tudisco.jaynotes`. Uninstalling leaves both
  in place.
