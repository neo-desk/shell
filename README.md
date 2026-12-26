# NeoShell

Runs in the background and shows notifications from other Neo apps: cards at the top right that slide in, stay for a time you choose in Settings, and go. Clicking a notification about a file opens it, a picture in Photos and a video in Videos; its Show in Files link opens the folder with the file selected and in view. The clock on a card puts it aside to be shown again in ten minutes, an hour, or tomorrow, marked with a bell when it comes back; reminders are kept across restarts, and `neo-shell --reminders` lists them. `neo-shell --notify "Title" "Body" [--image file] [--reveal file] [--open file]` sends one from a script. On Linux it also shows other apps' notifications, from browsers, chat apps or `notify-send`, by serving `org.freedesktop.Notifications` where no other desktop already does (on Neo's own desktop, that is): their pictures, their actions as buttons, clicking for the default one, staying until put away when they are urgent, and replacing or closing one shown before. In the background, on Windows and Linux, it keeps an index of each disk (on Linux, of the home folder) up to date, which NeoDisk and Apollo open with. On a Neo session on Linux this is where the rest of the shell will go. With **Tiling** turned on in Settings it is also a dynamic tiling window manager: it lays every app's windows out to share each screen and lays them out again as windows open, close or change screen. Control+Option with J/K moves between windows, Return makes one the main window, H/L change the main window's share, comma/period the number of main windows, Space the layout, F floats a window and R lays everything out again; dragging a window onto another swaps them. Where each window was before it was tiled is kept, and turning tiling off puts them back. On macOS this needs NeoShell allowed to control the computer, which is asked for from the Accessibility page of Settings (the switch itself is macOS's, under Privacy & Security, Accessibility); on Linux the desktop's own window manager places windows. On macOS, which scrolls the trackpad and the mouse the same way, it also turns round the scrolling of whichever Settings says is to differ, in every app, with the same leave.

Part of [Neo](https://github.com/neo-desk/toolkit), whose toolkit and shared parts it takes at the revision named in `Cargo.toml`.

```sh
cargo run                         # run it from here
cargo xtask install               # build it and add it to this computer's app launcher, following stable
cargo xtask install --from stable # or install the newest release (or --from nightly)
cargo xtask uninstall
cargo test
```

## Releases and updates

A tag `vX.Y.Z` matching the version in `Cargo.toml` releases that version on the **stable** channel; `main` is released every night it changes on the **nightly** channel, as the pre-release tagged `nightly` (`.github/workflows/release.yml`). An installed NeoShell looks at its channel when it starts, and installs anything newer to run from the next time it opens; while it runs, a notification says when something new is out. Its settings (⌘, or Ctrl+,) choose the channel, or Settings ▸ Updates does for every Neo app.
