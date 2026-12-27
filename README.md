# Cluster Flock

A three-lane endless runner for Android and desktop Linux (native Rust, no
game engine): floppy, jockey-less Nostriches charge through a farm. Solo is a classic runner; multiplayer (2-6, phone-hosted over Fray:
online room code, Nearby LAN, Bluetooth) puts everyone on one course with
real body contact, and eliminated birds become ghost architects who drop hay,
beams, mud and coin lures ahead of the survivors. Forked from the Stampede
shell; Bluetooth and the results table descend from Twang Thang.

Build spec: [docs/SPEC.md](docs/SPEC.md). Crate guides:
`crates/flock-core/README.md`, `docs/api/flock-session.md`,
`docs/api/flock-render.md`.

Controls: swipe left/right = change lane, up = jump, down = collapse/slide,
diagonals = diagonal jump / dive. Keyboard: arrows or WASD, Space = jump.
Ghost mode: pick a tool (1-4), tap a lit square.

App shell API: [docs/api/app-shell.md](docs/api/app-shell.md).

## Source dependencies

The ForgeSworn libraries come in as git dependencies pinned by revision in
`app/Cargo.toml` and `crates/flock-session/Cargo.toml`, so cargo fetches them
itself:
[signet-play](https://github.com/forgesworn/signet-play) (the `decented-signet`
crate: My Signet sign-in, online-play permission, the played-with book and
invites), [fray](https://github.com/forgesworn/fray) (`fray-net` and
`fray-relays`: rooms, links and relays),
[blockseed](https://github.com/forgesworn/blockseed) (the daily run's seed) and
[nostr-release-kit](https://github.com/forgesworn/nostr-release-kit) (updates,
More games and the release publisher). The fray crates are pinned to the same
revision signet-play uses, so cargo builds one copy. `Cargo.lock` pins
everything else.

Building the APK also compiles the kit's
Java, so `tools/build-apk.sh` needs a checkout of the kit at the pinned revision
(`../forgesworn/nostr-release-kit` by default, or set `KIT`), and refuses any
other revision.

## Desktop

```sh
cargo run -p gameflock                                # portrait window, starts on the splash
cargo run -p gameflock -- --screen home               # skip the splash
FLOCK_NO_VSYNC=1 cargo run -p gameflock               # if frames stall ~1 s each (X11 Fifo)
cargo test --workspace
```

Keys: Esc = Back. Mouse: left button = a finger, right button = a second finger.

## Signing in

Only online play needs a My Signet sign-in and its approval: hosting with a room
code, joining with a code or a link, and Keeps. Solo play, Flock practice, and
Bluetooth and same Wi-Fi games, hosting and joining, need neither. Screenshots
and tests don't either.

Someone who isn't signed in plays nearby as a guest. The others see the name
they typed, marked "not signed in". A guest's phone makes no relay or STUN
connection for a nearby game.

Who can join a room on a phone:

- **On the same Wi-Fi, anyone.** The room is listed under Nearby and there is no
  Accept step. The host can remove a player from the lobby.
- **Over Bluetooth, whoever the host accepts.** The host sees the joiner's
  verified persona, or the typed name and "not signed in".
- **By room code or link**, someone signed in and approved, on the same Wi-Fi too.

A nearby game hosted without signing in has no room code and can't be shared.

Phone controller (opt-in): started with `JOYSTICK_PIPE=1`, the desktop game
reads six-byte samples from stdin, which a companion launcher supplies: four
signed axes (-127 to 127), a button mask and a connection flag (1 =
connected). Button bits: 1 = jump, 2 = up, 4 = down, 8 = left, 16 = right.
Presses take the same path as the keyboard, diagonal window included; the
axes are read but not used yet. The input returns to neutral on disconnect,
at end of input and after 350 ms without a sample. The reader never starts on
Android or without the variable (`app/src/joystick.rs`).

Headless screenshot of any registered screen (no window; needs Vulkan or GL):

```sh
cargo run -p gameflock -- --shot home --out docs/notes/shot-home.png --size 1080x2400 --ppp 2.625
```

## Desktop packages

Linux x86_64, as a Debian package and an AppImage; each release has both on
its [GitHub page](https://github.com/decented/clusterflock/releases). Building
them needs `dpkg-dev` for the `.deb` and [appimagetool](https://github.com/AppImage/appimagetool) (on `PATH`,
or set `APPIMAGETOOL`) for the AppImage.

```sh
tools/build-desktop.sh                 # both
FORMATS=deb tools/build-desktop.sh     # just one: deb or appimage
```

Output: `~/.cache/flock-desktop/out/gameflock_<version>_amd64.deb` and
`gameflock_<version>_x86_64.AppImage`. Both hold the same stripped binary, the
desktop entry (`app/linux`) and the launcher icons; no library is bundled, and
neither is signed. The binary links only glibc and ALSA, and the script prints
the glibc it needs (2.35 when built on Ubuntu 24.04, so Ubuntu 22.04 and
Debian 12 onwards). Game data stays in `~/.local/share/gameflock`.

```sh
sudo apt install ~/.cache/flock-desktop/out/gameflock_<version>_amd64.deb
chmod +x gameflock_<version>_x86_64.AppImage && ./gameflock_<version>_x86_64.AppImage
```

## Android APK

No Gradle. Needs the Android SDK/NDK, `cargo-ndk` and a JDK.

```sh
tools/build-apk.sh
```

Output: `~/.cache/flock-android/out/gameflock_<version>_arm64-v8a.apk` and a
`gameflock.apk` symlink. `JOBS` (4), `NICE` (10), `PROFILE=debug` and
`ABI=x86_64` are optional. Release builds are signed with the project's
release key (`~/.flock-release/flock.keystore`, never committed); without it
the script falls back to a throwaway debug key, and such an APK cannot be
updated in place by a release-signed one. Application id `org.decented.gameflock`, activity
`.FlockActivity`, link scheme `gameflock://join`.

```sh
adb install -r ~/.cache/flock-android/out/gameflock.apk
adb shell am start -n org.decented.gameflock/.FlockActivity
adb logcat -s flock:V
```

## Releases

Signed releases are published on Nostr as kind 30063 events on the channel
`gameflock-android-apk`, by the release pubkey
`01b0f270e290f5cd48aa537392de04e4b22124c16d696de96158395a60343b0f`. The APK
signing certificate has SHA-256
`46fd4f7a80b700cd7d951c04e38fa3344405759d53d161de3e4dd06120fb3ace`. The app's
in-app updater trusts only that pubkey and checks the APK's size, SHA-256,
package and certificate before Android's own install prompt.

Each release is also on
[GitHub](https://github.com/decented/clusterflock/releases) with the APK and
the two desktop packages, their SHA-256 in the notes, and the APK is listed on
Zapstore (`zapstore.yaml`, read by `zsp publish`). The desktop packages are
not signed and are not on the Nostr channel or Zapstore: update them by
installing the next release's.

## Layout

- `app/` the `gameflock` crate (lib + desktop bin + Android cdylib).
- `crates/flock-core` the gameplay simulation (pure, deterministic, no I/O),
  `crates/flock-session` the match protocol (host authority, lobby,
  transports).
- `crates/flock-render` the wgpu 3D renderer, `crates/flock-audio` the
  synthesised sound bank (both inherited from the fork).
- `tools/build-apk.sh` the APK pipeline; `tools/build-desktop.sh` the Linux
  `.deb` and AppImage (desktop entry in `app/linux/`); `tools/release/` the release
  config (`release.json`) and the wrapper (`publish.sh`) that runs
  nostr-release-kit's publisher; `zapstore.yaml` the Zapstore listing.

## Assets

See `app/NOTICE` for third-party notices and the origin of the bundled art.

## Licence

MIT, see [LICENSE](LICENSE).

## Developer reference

[Starting points for developers and coding assistants](llms.txt) · Study a Rust three-lane runner with solo play and phone-hosted Fray multiplayer, for Android and desktop Linux.
