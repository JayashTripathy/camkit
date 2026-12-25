# Changelog

All notable changes to `camkit` are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and the project aims to follow [Semantic Versioning](https://semver.org/).

Every pull request should add an entry under `## [Unreleased]`, in the section
that best fits the change: `Added`, `Changed`, `Fixed`, `Removed`, `Security`
or `Maintenance`. Keep entries concise and written for the person who uses
`camkit`. The JSON output fields and the error codes in `Problem::code` are a
contract for scripts: note any change to them here.

## [Unreleased]

### Added

- Ready-built programs for macOS, Linux and Windows on each GitHub release, and an install script for
  macOS and Linux, so installing `camkit` no longer needs Rust.

## [0.0.3] - 2026-12-25

### Added

- `--fault vanish@START[:SECONDS]` makes a camera go silent as if its power or cable were cut:
  connections stay open, nothing is answered, and they are reset once it is back.
- `--fault loss:10%@…` loses that share of the video packets, over TCP and UDP.
- `--fault clock:-30@…` steps the timestamps by that many seconds within the same stream.
- A fault can be for several cameras: `live1,live7=freeze@30` or `live1-50=freeze@30`.
- With `--json`, `"event":"fault"` lines have a new field, `amount`: the percent of `loss` or the
  seconds of `clock`, else `null`. A fault for several cameras prints one line for each.

### Changed

- With `--onvif`, a camera that reboots or vanishes no longer answers ONVIF or scans, and `auth`
  turns away ONVIF logins too. Before, ONVIF went on as if nothing had happened.
- `Retry-After` during `busy` is the time until it is over, up to 60 s, instead of always 5.

## [0.0.2] - 2026-12-20

### Added

- `camkit completions <SHELL>` prints a Tab completion script for bash, zsh, fish, PowerShell
  or Elvish.
- `--fault KIND@START[:SECONDS][/EVERY]` on `camkit serve` breaks the camera on a schedule, once
  or repeating, to test how players recover: `freeze`, `reboot`, `busy`, `auth` and `jump`.
  `PATH=` in front targets one camera of `--streams`. With `--json`, each fault prints a new
  `"event":"fault"` line when it starts and ends.
- `--once` on `camkit serve` gives each player the video once, from its start, as `serve`
  did without `--loop` before.
- `--name` and `--id` on `camkit serve --onvif` set the name a recorder shows and what the
  camera's id is made from.

### Changed

- `camkit serve` loops by default, like a live camera. `--loop` is still accepted; give
  `--once` to play the video once.
- The command line is parsed with clap. A mistyped option now suggests the right one, such as
  `--streams` for `--streems`. Usage errors still exit with code 2 and, with `--json`, still
  print `"code":"usage"`, but their message text has changed. The binary grows by about 400 KB.
- `camkit serve` raises its own limit on open files as far as the system allows, so a
  thousand cameras with `--onvif` start on macOS, which allows 256 by default. When the limit
  is still too low, the advice says how to raise it instead of suggesting another port.
- With `--onvif`, a camera's ONVIF id, serial number and MAC address stay the same across
  restarts, made from the computer, the ONVIF port and the path. Before, they were new each time,
  so UniFi Protect and Home Assistant added the camera again after every restart.

## [0.0.1] - 2026-12-17

### Added

- `camkit discover` — finds ONVIF cameras on the local network with a WS-Discovery
  scan and lists each one's address and device service.
- `camkit check <URL>` — finds out, step by step, why a camera does or does not
  work: connection, RTSP, login, stream, codec, and whether pictures arrive
  over TCP and UDP.
- `camkit info <URL>` — codec, size, frame rate, bitrate, keyframes and sound.
- `camkit watch <URL>` — measures how stable a stream is, every second,
  reconnecting when it breaks.
- `camkit record <URL> <FILE>` — saves a stream to an MP4 file without
  re-encoding it.
- `camkit serve <FILE>` — serves an MP4 or MOV file (ordinary or fragmented,
  H.264 or H.265) as an RTSP stream over TCP or UDP, to any number of players,
  with `--loop`, `--login`, `--host`, `--port 0` (pick a free port and print
  the URL), and `--time`.
- `--onvif` on `camkit serve` answers ONVIF WS-Discovery so recorders and video
  systems add the fake camera by discovering it on the network.
- `--json` on every command prints newline-delimited JSON for scripts and
  agents; stable error codes come from `Problem::code`.

### Maintenance

- GitHub Actions: `CI` (fmt, clippy, test), `Lockfile` (`cargo metadata
  --locked`) and `Changelog` (every PR adds a changelog entry).
