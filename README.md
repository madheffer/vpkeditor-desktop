# VPK Editor for Windows

A small tray icon that keeps your [vpkeditor.xyz](https://vpkeditor.xyz) build in CS2 up to date with its server pack.

When a Zombie Escape server updates its content pack, a build you made earlier is missing the new models, and they
show up as ERROR in game. When Steam downloads the update itself, its files overrule your build and your changes are
gone. This app notices the new release, has the site rebuild your changes on top of it, and installs the result.

![The tray menu](docs/menu.png) ![The choices for one pack](docs/pack.png)

## What you can choose

Each pack has its own setting:

- **Update automatically**: a new release is built, downloaded and installed without a click.
- **Ask me first** (the default): you get a notification, and nothing happens until you click it.
- **Off**: the pack is left alone.

CS2 locks a pack while you are on a server that uses it, so nothing is swapped during a game. The new build is
downloaded and checked while you play, and goes in about ten seconds after you leave. Join again to load it.

The packs are independent: with a GFL and a Mapeadores build installed, each has its own line in the menu, its own
setting and its own updates.

## What it does on your PC

- **Reads** Steam's folder from the registry, and its library list and workshop record for CS2, to find the pack
  folders and their release. A build from the site is recognised by the `vpkeditor/preset.json` inside it.
- **Writes and deletes** only in `steamapps\workshop\content\730\<pack id>`, for packs you have a build in.
  Your build is kept there as `<pack id>.vpk` (or `_dir` and numbered parts when it is over 2 GB). Steam's own files
  for that pack and `publish_data.txt` are removed once your build is on the release they hold. If a swap is cut off,
  the next start undoes it.
- **Keeps** its settings, your sign-in and what it knows about your builds in `%APPDATA%\VpkEditor`. The sign-in is
  encrypted by Windows for your account, and signing out also ends it on the site.
- **Starts with Windows** only if you turn that on in the menu.
- Never touches the game's own files or its memory, and needs no driver or admin rights.

## What it sends

Only to `vpkeditor.xyz`: your sign-in key, the workshop id of a pack you have a build in, the number or SHA-256 of that
build, the settings saved inside it (`vpkeditor/preset.json`), and the release Steam has. The site needs these to
rebuild it. Everything goes over HTTPS, and the app refuses anything else. There is no analytics. Finished builds are downloaded from the site or its file storage.

The site itself is not part of this repository. The app cannot build a pack on its own.

## Is it safe to run?

The app has no paid certificate, so Windows warns about an unknown publisher the first time, and Smart App Control may
block it. You do not have to take our word for it:

- **Check a download.** Releases are compiled by GitHub from this code. With the [GitHub CLI](https://cli.github.com):
  `gh attestation verify vpkeditor.exe --repo madheffer/vpkeditor-desktop`
- **Or build it yourself**, as below.

## Build it yourself

Install [Rust](https://rustup.rs) (1.89 or newer) with the Visual Studio C++ build tools it asks for, then:

```
cargo test --locked
cargo build --release --locked
```

The app is `target\release\vpkeditor.exe`.

## Remove it

Turn off **Start with Windows**, choose **Sign out** and then **Quit** in the menu, and delete the exe and
`%APPDATA%\VpkEditor`. Your builds stay installed.

## Commands

```
vpkeditor                      show the icon next to the clock
vpkeditor once                 look at every pack once, finish what is due, and stop
vpkeditor update <id>          the same, and update this workshop id without asking
vpkeditor signin               sign in through the browser
```

Quit the app from its icon before you use `once` or `update`.

For testing, `VPKEDITOR_LIBRARY` points it at another Steam library and `VPKEDITOR_CONFIG_DIR` at another settings
folder, so your real ones stay untouched.

## Work on it

`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` have to pass; GitHub runs all three.

| File | What it does |
|---|---|
| `src/updater.rs` | decides when to ask the site, and follows a build until it is installed |
| `src/pack_folder.rs` | looks at a pack folder, swaps a build in, removes Steam's files |
| `src/api.rs` | every request to the site |
| `src/sign_in.rs` | the browser sign-in |
| `src/storage.rs` | settings, the encrypted sign-in, and a record of each pack |
| `src/vpk.rs`, `src/vdf.rs`, `src/steam.rs` | read VPK files and Steam's records |
| `src/tray/` | the icon, its menu, notifications, and the thread that does the work |
| `src/messages.rs`, `src/windows.rs` | what the player reads, and small wrappers around Windows calls |

MIT licensed. Not affiliated with Valve, Steam or any server community.
