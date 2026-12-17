# Changelog

All notable changes to `rtsp-tools` are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and the project aims to follow [Semantic Versioning](https://semver.org/).

Every pull request should add an entry under `## [Unreleased]`, in the section
that best fits the change: `Added`, `Changed`, `Fixed`, `Removed`, `Security`
or `Maintenance`. Keep entries concise and written for the person who uses
`rtsp`. The JSON output fields and the error codes in `Problem::code` are a
contract for scripts: note any change to them here.

## [Unreleased]

## [0.0.1] - 2026-12-17

### Added

- `rtsp discover` — finds ONVIF cameras on the local network with a WS-Discovery
  scan and lists each one's address and device service.
- `rtsp check <URL>` — finds out, step by step, why a camera does or does not
  work: connection, RTSP, login, stream, codec, and whether pictures arrive
  over TCP and UDP.
- `rtsp info <URL>` — codec, size, frame rate, bitrate, keyframes and sound.
- `rtsp watch <URL>` — measures how stable a stream is, every second,
  reconnecting when it breaks.
- `rtsp record <URL> <FILE>` — saves a stream to an MP4 file without
  re-encoding it.
- `rtsp serve <FILE>` — serves an MP4 or MOV file (ordinary or fragmented,
  H.264 or H.265) as an RTSP stream over TCP or UDP, to any number of players,
  with `--loop`, `--login`, `--host`, `--port 0` (pick a free port and print
  the URL), and `--time`.
- `--onvif` on `rtsp serve` answers ONVIF WS-Discovery so recorders and video
  systems add the fake camera by discovering it on the network.
- `--json` on every command prints newline-delimited JSON for scripts and
  agents; stable error codes come from `Problem::code`.

### Maintenance

- GitHub Actions: `CI` (fmt, clippy, test), `Lockfile` (`cargo metadata
  --locked`) and `Changelog` (every PR adds a changelog entry).
