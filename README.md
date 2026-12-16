# Fruit Basket launcher

The Fruit Basket launcher installs, updates and starts every emulator in Fruit Basket: 15 console emulators and one launcher for Windows, macOS and Linux; no BIOS files needed.

<img src="docs/media/hero.png" alt="The Fruit Basket library design, as drawn by Strawberry" width="480">

[![Download the Fruit Basket launcher](https://img.shields.io/badge/download-Fruit%20Basket%20launcher-c0392b)](https://projects.ethanaldrich.net/fruit-basket/launcher/) [![Latest release](https://img.shields.io/github/v/release/0x000NULL/fruit-basket-launcher?label=release)](https://github.com/0x000NULL/fruit-basket-launcher/releases/latest) [![GitHub downloads](https://img.shields.io/github/downloads/0x000NULL/fruit-basket-launcher/total?label=GitHub%20downloads)](https://github.com/0x000NULL/fruit-basket-launcher/releases) [![License: MIT](https://img.shields.io/github/license/0x000NULL/fruit-basket-launcher)](LICENSE)

Or download one emulator alone: https://projects.ethanaldrich.net/fruit-basket/

It's one window for the Fruit Basket emulators. It has the game library across every installed fruit. It installs
and updates the fruits, and it has a downloads queue and settings. There are paper and night themes, three window
sizes, and a couch mode for controllers.

Fifteen fruits are released today:

- Pomegranate (PS2)
- Strawberry (GBA)
- Fig (PS1)
- Starfruit (N64)
- Crabapple (NES)
- Mulberry (SNES)
- Olive (Game Boy and Game Boy Color)
- Pear (DS)
- Plum (Genesis and Mega Drive)
- Peach (Saturn, an early preview)
- Kumquat (PSP)
- Cherry (Master System and Game Gear)
- Kiwi (PC Engine and TurboGrafx-16)
- Durian (Neo Geo)
- Coconut (Atari 2600)

The rest show in the Basket as still growing.

It's built on the same crates as the emulators
([fruit-basket](https://github.com/0x000NULL/fruit-basket): `basket-ui`, `basket-app`, `basket-build`). So it looks
like them and handles input the same way. There's no async runtime and no web view. It's a `minifb` window drawn
with tiny-skia.

What it does:
- the Library: scan, play, play time, compat, dump check, saves
- the Basket and Downloads: install, update, roll back, uninstall
- Settings, including moving the basket and mapping the controller
- a controller everywhere, and couch mode
- updating itself from the site

See [CHANGELOG.md](CHANGELOG.md) for each release. [CONTRIBUTING.md](CONTRIBUTING.md) covers building, testing
and the project's rules.

## Using it

### Basket

- Every fruit from the site is here. There are three sections: in the basket, ready to install, and still growing.
- Pick one to install it, update it, or open it. Each fruit has its own Stable/Nightly choice.
- "Roll back…" goes to a build that's kept on disk, or to an older one from the site. "Uninstall" keeps games and
  saves unless you ask it not to.
- "Tell me when it's ripe" on a growing fruit shows a banner once it's released.
- "Update all" in the header queues every fruit that has a newer build.

### Downloads

- It shows the running job's Download, Verify and Install steps, then the queue, then the history.
- A failure says what happened on disk, usually nothing changed. It also has Try again.

### Library

- Everything the installed fruits can play, from each fruit's `games/` folder. Also any folders you added with
  "Add folder…".
- Zipped games too, for fruits that open zips themselves. Today that's every released fruit except Pomegranate and
  Fig. A zip goes to the fruit whose game is inside it.
- Neo Geo sets (`mslug.zip`) go to Durian by the chips inside them. Loose chips and the Neo Geo BIOS are never
  listed.
- Game Boy games say GB or GBC, from the cartridge header, and FIND matches it.
- "Play" or "Continue" starts the game in its fruit. The launcher keeps track of when you last played and for how
  long.
- The compat squares come from each fruit's compatibility list on the site. Where the site has a No-Intro or Redump
  list, each game is checked against it.
- "Remove" hides a game. It never deletes the file.
- "Saves · N" lists the game's save states. "Load" starts the game from one and "Delete" removes it.

### Couch mode

- It's a full-screen view for a TV and a controller. Start or the header's controller button opens it. B or ☰ goes
  back.
- LB/RB switch system, ←/→ pick a game, A continues, X opens its saves, and Y shows details.
- It opens by itself when a controller connects (Settings → Controller).
- Fruits whose emulators support it start full screen. They go back to the launcher when you quit.

### Keys and buttons

- Z / A: the big button, or the control with the ring
- arrows / D-pad: move the selection, or the ring
- C / Y: into the aside. X / B: back
- Tab, Shift+Tab: walk the controls
- /: FIND
- PgUp/PgDn / LB/RB: change tabs
- Enter / Start: couch mode
- Esc: quit (in couch mode it goes back to the desktop)
- "Map buttons…" in Settings changes the controller's buttons.

## Building

    cargo run                      # debug
    cargo build --profile dist     # what the releases ship
    cargo test                     # also renders every screen to target/shots/

It needs Rust 1.89 or newer (edition 2024). Linux needs `libasound2-dev libudev-dev libxkbcommon-dev libwayland-dev`.
GitHub Actions builds releases for Windows x64, Linux x64, macOS arm64 and macOS x64 from tags. Mirroring one to
the site ships it to every v1.0.0+ install as a self-update. So a tag goes there only after approval.

## Updates

The launcher checks the site's feed when it opens. If there's a newer launcher, it downloads it in the background.
Then it checks it against the signed feed, and a banner says it's ready. You can pick "Restart now", or it goes in
the next time the launcher opens. If the launcher is in a folder it can't write to, the banner offers "Download".
Launchers before v1.0.0 can't update themselves, so get v1.0.0 by hand once.

## Where builds come from

The launcher reads one feed,
`https://projects.ethanaldrich.net/fruit-basket/feed.json`, with its
`feed.json.minisig` next to it. This is how it decides what to trust:

1. The feed is signed with minisign. The public key is compiled in (`src/key.rs`, key ID `9A7C56F99E6460E9`). A
   feed that doesn't verify is refused, and the last good copy is kept.
2. A feed older than the one already accepted is refused, so an old signed feed can't be replayed.
3. The feed has the SHA-256 and size of every build. It has them for each fruit's compatibility and dump lists
   too. A download that doesn't match is deleted before anything on disk changes.
4. Each build is extracted next to the old one and renamed into place. Then the fruit's `current` file is
   rewritten. A failure at any step leaves the running build alone.
5. The launcher's own updates come from the same signed feed and are checked the same way. A new launcher also has
   to report the right `--version` before it's staged.

Everything lives under `~/FruitBasket/` (movable in Settings):

    <fruit>/builds/<build>/   <fruit>/current   <fruit>/games/   <fruit>/data/
    launcher/feed.json  launcher/feed.json.minisig  launcher/downloads/
    launcher/history.log  launcher/played.tsv  launcher/hashes.tsv  launcher/lists/
    launcher/update/      a launcher update waiting for the next start

`<fruit>/data/` holds saves and settings for a fruit that takes a data
folder (Pomegranate). Its memory cards and states move there from the
build folder the first time it runs. Settings → Storage →
**Move basket…** moves all of it to another folder or drive.

Settings are in `<config dir>/fruitbasket/settings.toml`.

### Testing against a local site

    FRUITBASKET_FEED=http://localhost:8765/fruit-basket/feed.json cargo run

Debug builds also accept two variables. `FRUITBASKET_KEY` (a minisign public key) lets a test feed be
signed with a throwaway key. `FRUITBASKET_CONFIG` (a settings file) means a test never touches the real
one. Release builds ignore both.

## Design and code

- `docs/mocks/`: the 32 mock screens the UI follows and the brand pack
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): modules, threads, the frame loop, and the release workflow
- [fruit-basket docs](https://github.com/0x000NULL/fruit-basket/tree/main/docs): the shared crates the launcher and the emulators are built on

## How it's built

Most of this code is written by an AI coding agent. I set the rules it works under and the
documents it can use. I write some of the code myself and review the rest. I test the builds by
hand and decide what ships.

## License

MIT licensed (see [LICENSE](LICENSE)). The MIT License doesn't cover the Fruit Basket name, marks and
icons. See [NOTICE](NOTICE).
