# camkit

A fake RTSP camera in one command. `camkit serve` turns an MP4 file into a camera that players,
recorders and video systems can connect to, log in to and discover over ONVIF. A single, super
small program, with no ffmpeg or GStreamer.

It also has the tools to find, check, watch and record real cameras.

## Install

On macOS or Linux:

```sh
curl -fsSL https://camkit-docs.vercel.app/install.sh | sh
```

On Windows, in PowerShell:

```powershell
irm https://camkit-docs.vercel.app/install.ps1 | iex
```

This puts one ready-built program in `~/.local/bin`, or in `%LOCALAPPDATA%\Programs\camkit` on
Windows; run it again to update. Set `CAMKIT_INSTALL_DIR` to install somewhere else. The files are
also on the [latest release](https://github.com/JayashTripathy/camkit/releases/latest). With Rust,
`cargo install camkit` works on all of them.

## A fake camera

![camkit serve runs a fake camera from a built-in test pattern, and a player shows its picture](docs/images/serve.svg)

```sh
camkit serve video.mp4 --loop                      # rtsp://127.0.0.1:8554/live
camkit serve video.mp4 --loop --login admin:secret # wants a login, like a real one
camkit serve video.mp4 --host 0.0.0.0              # for the whole network, not only this computer
```

It sends the video as it is stored, over TCP or UDP, to any number of players. The video must be
H.264 or H.265, in any of these: an MP4 or MOV file, ordinary or fragmented; a Matroska or WebM
file (`.mkv`, `.webm`); or a raw H.264 or H.265 elementary stream (`.h264`, `.h265`). The format is
read from the file itself, so a misnamed one still works. A raw stream carries no timing of its
own, so its frame rate comes from `--fps` (25 by default). With no file at hand, `--testsrc`
serves the built-in test pattern shown above.

Because it never encodes the video again, a stream costs very little. This is one 1280x720, 25 fps
H.264 clip sent to one player:

![CPU per stream: ffmpeg re-encoding 23%, ffmpeg and VLC stream copy 0.7%, camkit serve 0.5%. Peak memory: 238, 51, 41 and 4 MB](docs/images/benchmark.svg)

### Many cameras at once

`--streams <N>` makes one `serve` into many cameras, all on one port, each with its own path:

```console
$ camkit serve video.mp4 --loop --streams 100
video.mp4: H264, 10.0 s, 25.00 fps
100 streams: rtsp://127.0.0.1:8554/live1 … rtsp://127.0.0.1:8554/live100
```

They share the one file. With `--loop`, each starts at a different point in it, so they do not all
send a keyframe at the same moment. `--path cam` names them `/cam1`, `/cam2` and so on.

`--testsrc` works too, with each camera's name drawn in its picture. Its video is not compressed,
so use an MP4 file for large load tests.

## ONVIF discovery

Many recorders and video systems add a camera by finding it on the network, not by being given its
URL. With `--onvif`, the fake camera answers ONVIF, so they discover and add it the same way:

```sh
camkit serve video.mp4 --loop --host 0.0.0.0 --onvif       # found by a scan, added on its own
camkit serve video.mp4 --loop --host 0.0.0.0 --onvif --login admin:secret
```

It answers the discovery that scanners send, and enough of the ONVIF device and media services for
a system to read the camera's details and ask for its stream, which is the RTSP URL above. The
login, if any, is the same for ONVIF and for the stream.

- `--onvif-port <PORT>` sets the port of the ONVIF service [default: 8000]. Give each camera on a
  computer its own, as with `--port`.
- With `--streams <N>`, each camera is found on its own, and its ONVIF service has its own port,
  counting up from `--onvif-port`.
- Many fake cameras can run on one computer, from one `serve` or several, and a single scan finds
  them all: each answers for itself, the way separate real cameras would.
- `--advertise <IP>` sets the address to put in ONVIF replies, for the rare host where it cannot be
  worked out, such as behind Docker's network.
- A camera keeps its ONVIF id, serial number and MAC address across restarts, so a recorder such as
  UniFi Protect or Home Assistant knows it again instead of adding a new one. They are made from this
  computer, the ONVIF port and the path. Where those change, as in a new container each time, give
  `--id <TEXT>` and they are made from that instead.
- `--name <NAME>` sets the name a recorder shows [default: the file's name].

## Breaking the camera on purpose

Players and recorders must survive cameras that freeze, reboot, lose power or turn them away.
`--fault` makes the fake camera do that on a schedule, so a test can check that they recover:

```sh
camkit serve video.mp4 --loop --fault freeze@30:10    # no video from 30 s to 40 s
camkit serve video.mp4 --loop --streams 32 --fault live7=reboot@60:20   # one camera of 32
camkit serve video.mp4 --loop --fault reboot@60:10/300   # and again every 5 minutes, all night
camkit serve video.mp4 --loop --fault vanish@30:60       # the power is cut for a minute
camkit serve video.mp4 --loop --streams 100 --fault live1-20=loss:5%@0   # 20 bad cameras of 100
```

It is `KIND@START[:SECONDS][/EVERY]`, in seconds after serving starts, and can be given many
times. `/EVERY` repeats the fault that long after each start, until camkit stops; it must be longer
than `SECONDS`. Without `SECONDS` the fault lasts until camkit stops. In front, `live7=`,
`live1,live7=` or `live1-50=` is for those cameras of `--streams`; without it, for all.

| Kind | What players see |
|---|---|
| `freeze` | No video, but the connection stays and requests are answered. Afterwards the video goes on from now, at a keyframe |
| `vanish` | Silence, as when its power or cable is cut: connections stay open but no video or answer comes, and new ones hear nothing. Once back, it resets them |
| `reboot` | Dropped, and new connections refused until it is over. For one camera of several, which share a port, new connections to it are closed instead |
| `busy` | New players get `503 Service Unavailable`; those watching go on |
| `auth` | Every login is wrong, as after its password changed |
| `loss:10%` | That share of the video packets, picked at random, never arrives, over TCP too |
| `jump` | New SSRC, sequence numbers and timestamps, at once, as after the encoder restarted |
| `clock:-30` | Timestamps step by that many seconds, at once, in the same stream, as when NTP sets the camera's clock. Back when negative |

With `--onvif`, a camera that reboots or vanishes is gone from ONVIF and from scans too, and `auth`
turns away its ONVIF logins.

With `--json`, each fault prints `"event":"fault"` with `fault`, `path` (empty for every camera),
`state` (`started` or `ended`), `seconds`, `every` and `amount` (the percent or seconds of `loss` and
`clock`), each time, so a test knows when to expect it. A fault for several cameras prints one line
for each. Delay and jitter are better made with `tc netem` or Toxiproxy in front of camkit.

## Commands

| Command | What it does |
|---|---|
| `camkit serve <FILE>` | Is a fake camera: serves an MP4 file as an RTSP stream |
| `camkit discover` | Finds ONVIF cameras on the local network and shows their addresses |
| `camkit check <URL>` | Finds out step by step why a camera does or does not work |
| `camkit info <URL>` | Shows codec, size, frame rate, bitrate, keyframes and sound |
| `camkit watch <URL>` | Measures how stable a stream is, every second, reconnecting when it breaks |
| `camkit record <URL> <FILE>` | Saves a stream to an MP4 file, without encoding it again |
| `camkit completions <SHELL>` | Prints a script that completes commands and options as you type |

`camkit <COMMAND> --help` shows all options.

### Tab completion

To complete commands and options with Tab, load the script for your shell once:

```sh
echo 'source <(camkit completions bash)' >> ~/.bashrc
echo 'source <(camkit completions zsh)' >> ~/.zshrc   # after compinit
camkit completions fish > ~/.config/fish/completions/camkit.fish
```

`powershell` and `elvish` work too.

## What people use it for

With a fake camera:

- **Work without a camera on your desk.** `camkit serve video.mp4 --loop` turns any MP4 into a
  camera, so you can build and test a player, recorder or VMS against a real RTSP stream.
- **Load-test with many cameras.** `camkit serve video.mp4 --loop --streams 100` is a hundred
  cameras in one lean process, so you can find out how many a player or recorder survives without
  buying the hardware.
- **Test how players recover.** `--fault reboot@60:20` makes the camera drop everyone and refuse
  connections for 20 s, and `freeze`, `busy`, `auth` and `jump` break it in other ways real ones do.
- **Use it in automated tests.** `camkit serve video.mp4 --port 0 --json` picks a free port and
  prints the URL on its first line, so a test can start a camera, read the URL and connect to it.

With a real one:

- **Find the cameras on the network.** `camkit discover` lists the ONVIF cameras that answer a scan,
  with each one's address, so you know what is there before you point `check` at it.
- **Bring up a new camera.** It is plugged in but your recorder shows nothing. `camkit check <URL>`
  says where it stops: no connection, a login it will not take, or video that never arrives.
- **Choose TCP or UDP.** A camera that works at your desk freezes on the network. `check` tries
  both and tells you which one delivers pictures, so you set the recorder the right way.
- **Keep an eye on a flaky stream.** `camkit watch <URL> --time 3600` reports every second and
  reconnects on its own, so you can leave it running and see when, and how often, the camera drops.
- **Save what just happened.** `camkit record <URL> clip.mp4` keeps the stream exactly as the camera
  sent it, without encoding it again, so the picture is untouched and the file is small.

## Why does a camera not work?

`camkit check` tries each step in turn and says where it stops:

![camkit check finds a working login and video over TCP, but no video over UDP](docs/images/check.svg)

## Is the stream stable?

`camkit watch` prints a line every second, then a verdict:

![camkit watch reports frame rate, bitrate, lost packets and gaps every second, then says the stream is stable](docs/images/watch.svg)

## Logins

Put the login in the URL, or use `--login user:password`, or set `RTSP_LOGIN=user:password` to keep
it out of the list of running programs. Special characters in the password, such as `@` and `#`,
need no escaping, but quote the URL for your shell. Passwords are never printed, and a wrong one is
tried only once per check, because more tries can lock a camera.

## For scripts and AI agents

Nothing ever asks for input, and every command takes `--json`:

```console
$ camkit check rtsp://192.168.1.10/stream1 --json
{"ok":false,...,"error":{"code":"login_needed","message":"the camera wants a login","advice":"Put the login in the URL, ..."}}
```

- `check`, `info` and `record` print one object. `watch` and `serve` print one per line, each with
  an `event`. Other messages go to stderr.
- Exit codes: `0` worked, `1` did not work, `2` wrong usage.
- `watch`, `record` and `serve` run until stopped. `--time <SECONDS>` ends them, and so do Ctrl-C
  and `kill`, after which `record` and `watch` still finish the file and print their result.
- `watch` exits with `0` even if the stream broke; see `stable` in its last line.
- `serve --port 0 --json` picks a free port and prints the URL in its first line, `"event":"ready"`.
  With `--streams`, there is one such line for each camera.

| `error.code` | Meaning |
|---|---|
| `bad_url` | The URL is not valid |
| `unknown_host`, `unreachable`, `port_closed` | No connection |
| `not_rtsp` | Something else uses the port |
| `no_answer`, `connection_closed` | It stopped talking |
| `login_needed`, `wrong_login`, `login_unsupported`, `forbidden` | Login |
| `not_found` | Wrong path |
| `rejected` | Another error from the camera; the message has its status |
| `transport_refused`, `no_data` | No video this way. Try `--tcp` or `--udp` |
| `no_video`, `no_keyframe`, `unsupported`, `format_changed` | The video itself |
| `file_error`, `cannot_listen`, `usage` | On this side |

## Limits

- `record` saves video only, and only H.264 and H.265. `serve` sends video only.
- No encrypted streams (`rtsps://`) and no RTSP through HTTP.
- `serve` cannot pause or seek, and plays all of a video that was trimmed with an MP4 edit list, as
  some phones do.
- `--onvif` answers discovery and enough of the device and media services to be found and added. It
  is not full ONVIF (no Profile S, events, PTZ or snapshots), and streams only video.
