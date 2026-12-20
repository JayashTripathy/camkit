//! What can go wrong with a stream, in words that help to fix it.

use crate::json::{object, Json};
use std::fmt;
use std::io;

/// How the system says that a process has all the open files it may have.
const OUT_OF_FILES: &str = "Too many open files";

/// Whether this process may open no more files or sockets.
pub fn is_out_of_files(error: &io::Error) -> bool {
    #[cfg(unix)]
    return error.raw_os_error() == Some(libc::EMFILE);
    #[cfg(not(unix))]
    return error.to_string().contains(OUT_OF_FILES);
}

#[derive(Clone, Debug, PartialEq)]
pub enum Problem {
    BadUrl(String),
    UnknownHost(String),
    PortClosed(u16),
    Unreachable(String),
    NotRtsp,
    NoAnswer(&'static str),
    LoginNeeded,
    WrongLogin,
    LoginUnsupported(String),
    Forbidden,
    NotFound,
    TransportRefused(&'static str),
    Rejected {
        request: &'static str,
        status: u16,
        reason: String,
    },
    NoVideo,
    NoData(&'static str),
    NoKeyframe,
    Closed,
    /// The server said that the video is over. Normal for a file.
    Ended,
    Unsupported(String),
    FormatChanged,
    File(String),
    CannotListen(String),
}

impl Problem {
    /// A short name for scripts. These must never change.
    pub fn code(&self) -> &'static str {
        match self {
            Problem::BadUrl(_) => "bad_url",
            Problem::UnknownHost(_) => "unknown_host",
            Problem::PortClosed(_) => "port_closed",
            Problem::Unreachable(_) => "unreachable",
            Problem::NotRtsp => "not_rtsp",
            Problem::NoAnswer(_) => "no_answer",
            Problem::LoginNeeded => "login_needed",
            Problem::WrongLogin => "wrong_login",
            Problem::LoginUnsupported(_) => "login_unsupported",
            Problem::Forbidden => "forbidden",
            Problem::NotFound => "not_found",
            Problem::TransportRefused(_) => "transport_refused",
            Problem::Rejected { .. } => "rejected",
            Problem::NoVideo => "no_video",
            Problem::NoData(_) => "no_data",
            Problem::NoKeyframe => "no_keyframe",
            Problem::Closed => "connection_closed",
            Problem::Ended => "stream_ended",
            Problem::Unsupported(_) => "unsupported",
            Problem::FormatChanged => "format_changed",
            Problem::File(_) => "file_error",
            Problem::CannotListen(_) => "cannot_listen",
        }
    }

    pub fn advice(&self) -> Option<&'static str> {
        Some(match self {
            Problem::UnknownHost(_) => "Check the address for typing mistakes.",
            Problem::PortClosed(_) => {
                "Check the port, and that RTSP is turned on in the camera's settings. \
                 Most cameras use port 554."
            }
            Problem::Unreachable(_) => {
                "Check that the camera is on, the address is right, and this computer is on the \
                 same network or VPN. A firewall may also be in the way."
            }
            Problem::NotRtsp => "Something else uses this port. Cameras usually have RTSP on 554.",
            Problem::NoAnswer(_) | Problem::Closed => {
                "The camera may be busy or have too many viewers. Close other viewers, or restart it."
            }
            Problem::LoginNeeded => {
                "Put the login in the URL, rtsp://user:password@host/path, or use --login."
            }
            Problem::WrongLogin => {
                "Check the user name and password. Some cameras have separate users for video. \
                 Several wrong tries can lock the account for a while."
            }
            Problem::Forbidden => "This user may not watch video. Check its rights in the camera.",
            Problem::NotFound => {
                "The path after the address is wrong. Look up the RTSP URL for this camera model."
            }
            Problem::TransportRefused("UDP") => "Use TCP.",
            Problem::TransportRefused(_) => "Try --udp.",
            Problem::NoData("UDP") => "A firewall or router probably blocks UDP. Use TCP.",
            Problem::NoData(_) => "The camera accepted the request but sends nothing. Restart it.",
            Problem::NoKeyframe => {
                "Players show nothing until a keyframe comes. Set a shorter keyframe interval \
                 (also called I-frame interval or GOP) in the camera."
            }
            Problem::FormatChanged => "Record again to get the new format.",
            Problem::CannotListen(why) if why.contains(OUT_OF_FILES) => {
                "Each camera needs a few open files. Allow more with `ulimit -n 10240` in the same \
                 shell, or serve fewer --streams."
            }
            Problem::CannotListen(_) => "Choose another port with --port.",
            _ => return None,
        })
    }

    pub fn json(&self) -> Json {
        object! {
            "code" => self.code(),
            "message" => self.to_string(),
            "advice" => self.advice(),
        }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::BadUrl(why) => write!(f, "the URL is not valid: {why}"),
            Problem::UnknownHost(host) => write!(f, "no computer or camera is named {host}"),
            Problem::PortClosed(port) => {
                write!(f, "the address answers, but port {port} is closed")
            }
            Problem::Unreachable(why) => write!(f, "cannot reach the address: {why}"),
            Problem::NotRtsp => f.write_str("the port is open, but it does not speak RTSP"),
            Problem::NoAnswer(request) => write!(f, "no answer to {request}"),
            Problem::LoginNeeded => f.write_str("the camera wants a login"),
            Problem::WrongLogin => f.write_str("the camera does not accept this login"),
            Problem::LoginUnsupported(kind) => {
                write!(f, "the camera wants a kind of login that is not supported: {kind}")
            }
            Problem::Forbidden => f.write_str("this user is not allowed to watch"),
            Problem::NotFound => f.write_str("the camera has no stream at this path"),
            Problem::TransportRefused(kind) => write!(f, "the camera does not offer {kind}"),
            Problem::Rejected { request, status, reason } => {
                write!(f, "the camera answered {request} with {status} {reason}")
            }
            Problem::NoVideo => f.write_str("the stream has no video"),
            Problem::NoData(kind) => write!(f, "no video arrives over {kind}"),
            Problem::NoKeyframe => f.write_str("video arrives, but no complete keyframe"),
            Problem::Closed => f.write_str("the camera closed the connection"),
            Problem::Ended => f.write_str("the stream ended"),
            Problem::Unsupported(what) => write!(f, "not supported: {what}"),
            Problem::FormatChanged => f.write_str("the camera changed its video format"),
            Problem::File(why) | Problem::CannotListen(why) => f.write_str(why),
        }
    }
}
