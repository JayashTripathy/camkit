//! The command line: every command and option with its help, parsed by clap, which also writes
//! the shell completion scripts from the same definitions.

use crate::auth::Login;
use crate::serve::fault::Fault;
use crate::Options;
use clap::error::ErrorKind;
use clap::{Args, CommandFactory, Parser, Subcommand};
use std::ffi::OsString;
use std::net::IpAddr;
use std::time::Duration;

const AFTER_HELP: &str = "\
`camkit <COMMAND> --help` shows the options of a command.

For scripts and AI agents:
  --json       Every command has it. Results go to stdout, as one JSON object, or one per line
               from `watch` and `serve`. Failures have error.code, error.message, error.advice
  --time <S>   Ends `watch`, `record` and `serve`, which otherwise run until stopped
  RTSP_LOGIN   Environment variable with user:password, to keep it out of command lines
  Exit codes   0 worked, 1 did not work, 2 wrong usage. Nothing ever asks for input

Examples:
  camkit serve video.mp4 --loop
  camkit discover
  camkit check 'rtsp://admin:secret@192.168.1.10/stream1'
  camkit info rtsp://192.168.1.10/stream1 --login admin:secret --json
  camkit watch rtsp://192.168.1.10/stream1 --time 60 --json
  camkit record rtsp://192.168.1.10/stream1 clip.mp4 --time 30
  camkit completions zsh";

/// A fake RTSP camera in one command, with the tools to check, watch and record real ones.
#[derive(Parser)]
#[command(name = "camkit", version, after_help = AFTER_HELP, max_term_width = 100)]
pub struct Cli {
    #[command(subcommand)]
    command: Command,

    /// Print JSON
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Be a fake camera: serve a video file as an RTSP stream
    ///
    /// Serves a video file with H.264 or H.265 as an RTSP stream: MP4 or MOV, Matroska or WebM
    /// (.mkv, .webm), or a raw H.264 or H.265 elementary stream (.h264, .h265). The format is
    /// found from the file, not its extension. A raw stream carries no timing; set it with --fps.
    ///
    /// With --streams N, one process serves N cameras over one port, at paths /live1 … /liveN (from
    /// --path), sharing the file (or a per-stream labelled test pattern). With --onvif each is its
    /// own discoverable ONVIF camera, on its own port from --onvif-port upward.
    ///
    /// With --json, the first line has `event` ready and the `url`, and a line follows for whatever
    /// a player does. Port 0 picks a free port.
    Serve(Serve),

    /// Find ONVIF cameras on the local network and show their addresses
    ///
    /// Sends a WS-Discovery probe to the ONVIF multicast group and lists every camera that
    /// answers, with its address and device service. Cameras on another subnet, or behind a
    /// firewall that blocks multicast, do not appear even when `camkit check` can still reach them
    /// by their address.
    ///
    /// With --json, prints one object with a `count` and a `cameras` array.
    Discover {
        /// Seconds to listen for answers [default: 3]
        #[arg(long, value_name = "S", value_parser = seconds, allow_negative_numbers = true)]
        time: Option<Duration>,
    },

    /// Find out step by step why a camera does or does not work
    ///
    /// Tries the address, RTSP, login and path, then waits for a picture over TCP and over UDP.
    /// One of them is enough for exit code 0. A wrong password is tried only once, as more can
    /// lock a camera.
    Check {
        /// The camera's stream, rtsp://...
        url: OsString,
        #[command(flatten)]
        client: Client,
    },

    /// Show codec, size, frame rate, bitrate, keyframes and sound
    ///
    /// Shows codec, size, frame rate, bitrate, keyframes and sound. Takes 3 to 12 seconds to
    /// measure.
    Info {
        /// The camera's stream, rtsp://...
        url: OsString,
        #[command(flatten)]
        client: Client,
    },

    /// Measure how stable a stream is, every second
    ///
    /// Measures how stable a stream is, reconnecting when it breaks, and sums up at the end.
    ///
    /// With --json, prints one object per line, with `event` one of: connected, sample,
    /// disconnected, cannot_connect, summary. The summary has `stable`: true if nothing was lost,
    /// stalled or broke.
    Watch {
        /// The camera's stream, rtsp://...
        url: OsString,
        #[command(flatten)]
        client: Client,
        /// Stop after this many seconds [default: at Ctrl-C]
        #[arg(long, value_name = "S", value_parser = seconds, allow_negative_numbers = true)]
        time: Option<Duration>,
        /// Seconds between lines [default: 1]
        #[arg(long, value_name = "S", value_parser = seconds, allow_negative_numbers = true)]
        every: Option<Duration>,
    },

    /// Save a stream to an MP4 file, without encoding it again
    ///
    /// Saves a stream to an MP4 file, without encoding it again. Video only, no sound.
    ///
    /// The file can be played even if recording is cut off. It starts at the first keyframe.
    Record {
        /// The camera's stream, rtsp://...
        url: OsString,
        /// The MP4 file to save to
        file: OsString,
        #[command(flatten)]
        client: Client,
        /// Seconds of video to record [default: until Ctrl-C]
        #[arg(long, value_name = "S", value_parser = seconds, allow_negative_numbers = true)]
        time: Option<Duration>,
        /// Replace the file if it exists
        #[arg(long)]
        force: bool,
    },

    /// Print a completion script for your shell
    ///
    /// Prints a script that completes camkit's commands and options as you type them.
    ///
    /// To load it in every new shell:
    ///   bash  Add to ~/.bashrc:  source <(camkit completions bash)
    ///   zsh   Add to ~/.zshrc, after compinit:  source <(camkit completions zsh)
    ///   fish  Run once:  camkit completions fish > ~/.config/fish/completions/camkit.fish
    #[command(verbatim_doc_comment)]
    Completions {
        /// The shell to complete in
        shell: clap_complete::Shell,
    },
}

/// The options of every command that connects to a camera.
#[derive(Args)]
struct Client {
    /// Login, if it is not in the URL. Also read from RTSP_LOGIN
    #[arg(long, value_name = "USER:PASSWORD", value_parser = login)]
    login: Option<Login>,
    /// Get the video over TCP
    #[arg(long, overrides_with = "udp")]
    tcp: bool,
    /// Get the video over UDP
    #[arg(long, overrides_with = "tcp")]
    udp: bool,
    /// Seconds to wait for an answer or for video [default: 10]
    #[arg(long, value_name = "S", value_parser = seconds, allow_negative_numbers = true)]
    timeout: Option<Duration>,
}

#[derive(Args)]
struct Serve {
    /// The video file to serve: MP4, MOV, or a raw H.264 or H.265 stream
    #[arg(required_unless_present = "testsrc")]
    file: Option<OsString>,

    /// Frame rate for a raw .h264 or .h265 stream [default: 25]
    ///
    /// Frame rate for a raw .h264 or .h265 elementary stream, which carries no timing of its own.
    /// Ignored for MP4 and MOV files, which time themselves.
    #[arg(long, value_name = "FPS", value_parser = positive)]
    fps: Option<f64>,

    /// Serve a built-in colour-bar test pattern instead of a file
    ///
    /// Serves a built-in colour-bar test pattern instead of a file, so no MP4 is needed
    /// [default: 640x480@25]. Uncompressed, so use it to test one or a few streams, not for
    /// density.
    #[arg(
        long,
        value_name = "WxH@FPS",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = ""
    )]
    testsrc: Option<String>,

    /// Serve N cameras at once over one port, at /live1 … /liveN [default: 1]
    #[arg(long, value_name = "N", value_parser = at_least_one)]
    streams: Option<usize>,

    /// Play forever, the same to everyone, like a live camera. On by default
    #[arg(short = 'l', long = "loop", overrides_with = "once")]
    is_loop: bool,

    /// Give each player the video once, from its start, then end the stream
    #[arg(long, overrides_with = "is_loop")]
    once: bool,

    /// Port to listen on [default: 8554]
    #[arg(short, long)]
    port: Option<u16>,

    /// Path in the stream's URL [default: /live]
    #[arg(long)]
    path: Option<String>,

    /// Address to listen on [default: 127.0.0.1, this computer only]
    ///
    /// Address to listen on [default: 127.0.0.1, this computer only]. 0.0.0.0 lets the whole
    /// network watch.
    #[arg(long, value_name = "IP")]
    host: Option<IpAddr>,

    /// Ask players for this login. Also read from RTSP_LOGIN
    #[arg(long, value_name = "USER:PASSWORD", value_parser = login)]
    login: Option<Login>,

    /// Also answer ONVIF discovery, so a VMS finds and adds the camera on its own
    ///
    /// Also answers ONVIF discovery, so a VMS finds and adds the camera on its own. One responder
    /// serves every camera on the host.
    #[arg(long)]
    onvif: bool,

    /// Port for the ONVIF service [default: 8000]
    #[arg(long, value_name = "PORT")]
    onvif_port: Option<u16>,

    /// Address to put in ONVIF replies, for hosts where it cannot be guessed
    #[arg(long, value_name = "IP")]
    advertise: Option<IpAddr>,

    /// Camera name shown over ONVIF [default: the file's name]
    #[arg(long)]
    name: Option<String>,

    /// Makes the ONVIF id, serial and MAC address
    ///
    /// Makes the ONVIF id, serial and MAC address. They stay the same across restarts anyway,
    /// made from this computer, the ONVIF port and the path; give --id where those change, as in
    /// a new container.
    #[arg(long, value_name = "TEXT")]
    id: Option<String>,

    /// Break the camera on a schedule, to test how players recover
    ///
    /// Breaks the camera on a schedule, to test how players recover. Give it as
    /// KIND@START[:SECONDS][/EVERY], seconds after serving starts, as many times as needed.
    /// /EVERY repeats it that long after each start. Without SECONDS it lasts until camkit stops.
    /// In front, live7=, live1,live7= or live1-50= is for those cameras of --streams. Kinds:
    ///   freeze    no video, but the connection stays and requests are answered
    ///   vanish    as if its power were cut: silence, and connections left hanging
    ///   reboot    players are dropped, new connections refused
    ///   busy      new players get 503 Service Unavailable
    ///   auth      every login is wrong
    ///   loss:10%  that share of the video packets is lost
    ///   jump      new SSRC, sequence numbers and timestamps; give no SECONDS
    ///   clock:-30 timestamps step by that many seconds; give no SECONDS
    #[arg(long, value_name = "FAULT", value_parser = Fault::parse, verbatim_doc_comment)]
    fault: Vec<Fault>,

    /// Stop after this many seconds [default: at Ctrl-C]
    #[arg(long, value_name = "S", value_parser = seconds, allow_negative_numbers = true)]
    time: Option<Duration>,
}

/// What the command line asks for.
pub enum Parsed {
    /// Run this command with these options.
    Run(&'static str, Box<Options>),
    /// It printed help or the version, or, without --json, why the usage is wrong.
    Done { wrong_usage: bool },
    /// With --json: the usage is wrong, and this says why.
    WrongUsage(String),
}

/// Parses the command line. Help, the version and completion scripts are printed here.
pub fn parse(arguments: Vec<OsString>, is_json: bool) -> Parsed {
    let cli = match Cli::try_parse_from(arguments) {
        Ok(cli) => cli,
        Err(error) => {
            return match error.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
                    let _ = error.print();
                    Parsed::Done { wrong_usage: false }
                }
                _ if is_json => {
                    // The first line, as "error: the reason", is all a script needs.
                    let text = error.render().to_string();
                    let line = text.lines().next().unwrap_or_default();
                    Parsed::WrongUsage(line.trim_start_matches("error: ").to_string())
                }
                _ => {
                    let _ = error.print();
                    Parsed::Done { wrong_usage: true }
                }
            };
        }
    };
    let json = cli.json;
    let mut options = Options { json, ..Options::default() };
    let client = |client: Client, options: &mut Options| {
        options.login = client.login;
        options.timeout = client.timeout;
        options.transport = match (client.tcp, client.udp) {
            (true, _) => Some(crate::client::Transport::Tcp),
            (_, true) => Some(crate::client::Transport::Udp),
            _ => None,
        };
    };
    let command = match cli.command {
        Command::Serve(serve) => {
            options.values.extend(serve.file);
            options.fps = serve.fps;
            options.testsrc = serve.testsrc;
            options.streams = serve.streams;
            // Cameras loop, as live ones do, unless --once; --loop stays for old command lines.
            options.is_loop = !serve.once;
            options.port = serve.port;
            options.path = serve.path;
            options.host = serve.host;
            options.login = serve.login;
            options.onvif = serve.onvif;
            options.onvif_port = serve.onvif_port;
            options.advertise = serve.advertise;
            options.name = serve.name;
            options.id = serve.id;
            options.faults = serve.fault;
            options.time = serve.time;
            "serve"
        }
        Command::Discover { time } => {
            options.time = time;
            "discover"
        }
        Command::Check { url, client: c } => {
            options.values.push(url);
            client(c, &mut options);
            "check"
        }
        Command::Info { url, client: c } => {
            options.values.push(url);
            client(c, &mut options);
            "info"
        }
        Command::Watch { url, client: c, time, every } => {
            options.values.push(url);
            client(c, &mut options);
            (options.time, options.every) = (time, every);
            "watch"
        }
        Command::Record { url, file, client: c, time, force } => {
            options.values.extend([url, file]);
            client(c, &mut options);
            (options.time, options.force) = (time, force);
            "record"
        }
        Command::Completions { shell } => {
            clap_complete::generate(shell, &mut Cli::command(), "camkit", &mut std::io::stdout());
            return Parsed::Done { wrong_usage: false };
        }
    };
    if options.login.is_none() {
        let login = std::env::var("RTSP_LOGIN").ok();
        options.login = login.filter(|login| !login.is_empty()).map(|login| Login::parse(&login));
    }
    Parsed::Run(command, Box::new(options))
}

fn seconds(text: &str) -> Result<Duration, String> {
    let seconds: f64 =
        text.parse().map_err(|_| format!("\"{text}\" is not a number of seconds"))?;
    // Also says no to "nan" and to more than a century.
    match seconds > 0.0 && seconds < 4e9 {
        true => Ok(Duration::from_secs_f64(seconds)),
        false => Err("must be more than 0 seconds".into()),
    }
}

fn positive(text: &str) -> Result<f64, String> {
    match text.parse::<f64>() {
        Ok(fps) if fps > 0.0 && fps < 1000.0 => Ok(fps),
        Ok(_) => Err("must be between 0 and 1000".into()),
        Err(_) => Err(format!("\"{text}\" is not a number")),
    }
}

fn at_least_one(text: &str) -> Result<usize, String> {
    match text.parse() {
        Ok(0) => Err("must be at least 1".into()),
        Ok(count) => Ok(count),
        Err(_) => Err(format!("\"{text}\" is not a whole number")),
    }
}

fn login(text: &str) -> Result<Login, String> {
    Ok(Login::parse(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_is_well_formed() {
        Cli::command().debug_assert();
    }
}
