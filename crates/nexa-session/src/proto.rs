//! Envelopes for the Control and Input streams, and what §3.4 leaves out.
//!
//! §3.1 frames each message as `varint length + protobuf`, but protobuf does not say
//! which message a body is, and both streams carry several kinds. Every body on the
//! Control and Input streams is therefore one of the two `oneof` envelopes below. The
//! Clipboard stream already has its own (`nexa_clip::ClipMessage`).
//!
//! ```protobuf
//! message SessionReject { RejectReason reason = 1; string message = 2; }
//! message StreamRequest { Mode mode = 1; uint32 fps = 2;     // viewer → host, 0 = host's choice
//!                         uint32 display = 3;                // index into SessionAccept.displays
//!                         StreamQuality quality = 4;         // how high the bitrate may go
//!                         uint32 lines = 5;                  // 0 = fit the window below, 1 = native
//!                         uint32 window_w = 6; uint32 window_h = 7; }  // the viewer's view, pixels
//! message Goodbye       { CloseReason reason = 1; string message = 2; }
//! message CursorMoved   { sint32 x = 1; sint32 y = 2; uint32 display = 3; }  // host → viewer
//! message AudioControl  { bool enabled = 1; }                // viewer → host
//! message ControlMsg { oneof body {
//!   ClientHello hello = 1;  AuthStep auth = 2;  SessionAccept accept = 3;
//!   SessionReject reject = 4;  StreamRequest request = 5;  StreamConfig config = 6;
//!   FocusContext focus = 7;  Goodbye bye = 8;  PathSwitch path_switch = 9;
//!   CursorShape cursor_shape = 20;  CursorSet cursor_set = 21;
//!   CursorMoved cursor_moved = 22;  AudioControl audio = 23;
//!   CandidateUpdate candidates = 24;
//! } }
//! message CandidateUpdate { repeated WireCandidate candidates = 1; }   // §4.5, both ways
//! ```
//!
//! §6.9 cursor messages, as this implementation fills them in:
//! - `CursorShape.id` is a hash of the image, hot spot and size, so the same cursor
//!   always has the same id and is sent once per session. `w`, `h`, `hot_x` and
//!   `hot_y` are in **stream pixels**: the size the cursor covers on the video, which
//!   is what the viewer needs to draw it at the right size. `png` may have more
//!   pixels than `w`×`h` (a Retina cursor); the viewer uses them for sharpness.
//! - `CursorSet` names the current shape and says whether it is `hidden`. It always
//!   follows the `CursorShape` for a new id. A hidden cursor keeps its `id` (0 from a
//!   host up to 0.1.14, or with no shape yet): the viewer shows the cursor again when
//!   its own pointer moves, whatever the host goes on saying (a Mac says "hidden"
//!   from a key press until a mouse at the Mac itself moves).
//! - `CursorMoved` is in stream pixels of `display`. The host sends it only when its
//!   cursor moved somewhere other than where the viewer last put it, i.e. when a
//!   program (or the person at the host) moved it.
//! - None of the three are sent in game mode, where the cursor is drawn into the
//!   video, nor when the session has no input permission (the host's cursor is
//!   then drawn into the video in every mode, because the viewer's own pointer does
//!   not drive it).
//!
//! `AudioControl` turns the host's audio capture on and off (the viewer's mute).
//! The host ignores it unless the session was granted the audio permission.
//!
//! ```text
//! message InputMsg { oneof body {
//!   KeyEvent key = 1;  ButtonEvent button = 2;  TextInput text = 3;  KeyStateSync sync = 4;
//! } }
//! ```

use nexa_wire::control::{
    AuthStep, ButtonEvent, ClientHello, CursorSet, CursorShape, Display, FocusContext, KeyEvent,
    KeyStateSync, PathSwitch, SessionAccept, StreamConfig, TextInput,
};
use prost::{Enumeration, Message, Oneof};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Enumeration)]
#[repr(i32)]
pub enum RejectReason {
    Unspecified = 0,
    VersionMismatch = 1,
    AuthFailed = 2,
    RateLimited = 3,
    NotPaired = 4,
    ConsentDenied = 5,
    NoCommonCodec = 6,
    Timeout = 7,
    MethodUnavailable = 8,
    Internal = 9,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Enumeration)]
#[repr(i32)]
pub enum CloseReason {
    Unspecified = 0,
    /// The person at the host ended the session.
    HostEnded = 1,
    /// The viewer closed the session.
    ViewerEnded = 2,
    /// A newer session took over (§5.3).
    Replaced = 3,
    /// Capture or encode could not continue.
    PipelineFailed = 4,
    /// The agent is exiting.
    Shutdown = 5,
}

#[derive(Clone, PartialEq, Message)]
pub struct SessionReject {
    #[prost(enumeration = "RejectReason", tag = "1")]
    pub reason: i32,
    #[prost(string, tag = "2")]
    pub message: String,
}

/// Viewer's first message after [`SessionAccept`], and how it later switches mode (§6.7).
#[derive(Clone, PartialEq, Message)]
pub struct StreamRequest {
    #[prost(enumeration = "nexa_wire::control::Mode", tag = "1")]
    pub mode: i32,
    #[prost(uint32, tag = "2")]
    pub fps: u32,
    /// Which of `SessionAccept.displays` to stream (§6.7). 0 is the first.
    #[prost(uint32, tag = "3")]
    pub display: u32,
    /// How high the bitrate may go. Hosts before it send as Auto.
    #[prost(enumeration = "StreamQuality", tag = "4")]
    pub quality: i32,
    /// The most lines to send: [`LINES_AUTO`] fits the viewer's window (or, with no
    /// window given, sends the host's own pixels), [`LINES_NATIVE`] always the host's own.
    #[prost(uint32, tag = "5")]
    pub lines: u32,
    /// The viewer's view in pixels, for [`LINES_AUTO`]; 0 when it has not said.
    #[prost(uint32, tag = "6")]
    pub window_w: u32,
    #[prost(uint32, tag = "7")]
    pub window_h: u32,
    /// Stream slot on this connection (`0` = primary stream, `1..max_streams` = secondary).
    /// Must stay `0` when talking to a legacy host (`max_streams <= 1`).
    #[prost(uint32, tag = "8")]
    pub stream_id: u32,
    /// When `true`, closes `stream_id` without ending the session.
    /// Must stay `false` when talking to a legacy host (`max_streams <= 1`).
    #[prost(bool, tag = "9")]
    pub close_stream: bool,
    /// Viewer display scale factor × 100 (e.g. `100` = 1×, `200` = 2× Retina; `0` = unspecified).
    #[prost(uint32, tag = "10")]
    pub scale_x100: u32,
    /// When `true`, requests the host to resize a `resizable` virtual display to match
    /// `(window_w, window_h, scale_x100)` within encoder limits and host policy.
    #[prost(bool, tag = "11")]
    pub match_display: bool,
    /// Stable [`Display::uid`] to bind to this stream. When non-zero, strictly wins over
    /// `display` (tag 3) and rejects stale UIDs instead of falling back to a list index.
    #[prost(uint64, tag = "12")]
    pub display_uid: u64,
}

/// `StreamRequest.lines`: fit the viewer's window.
pub const LINES_AUTO: u32 = 0;
/// `StreamRequest.lines`: the host's own pixels, whatever the window.
pub const LINES_NATIVE: u32 = 1;

/// How the viewer weighs picture against network (the web page's choices too).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Enumeration)]
#[repr(i32)]
pub enum StreamQuality {
    /// Whatever the network carries.
    Auto = 0,
    /// The host's own pixels, as much bitrate as the network carries.
    Clear = 1,
    /// A moderate ceiling: smooth on most networks.
    Balanced = 2,
    /// A weak network: 720 lines, 30 fps, a low ceiling.
    Weak = 3,
}

/// Host → viewer: a program on the host moved the cursor (§6.9). Stream pixels.
#[derive(Clone, PartialEq, Message)]
pub struct CursorMoved {
    #[prost(sint32, tag = "1")]
    pub x: i32,
    #[prost(sint32, tag = "2")]
    pub y: i32,
    #[prost(uint32, tag = "3")]
    pub display: u32,
}

/// Viewer → host: start or stop sending system audio (the viewer's mute).
#[derive(Clone, PartialEq, Message)]
pub struct AudioControl {
    #[prost(bool, tag = "1")]
    pub enabled: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct Goodbye {
    #[prost(enumeration = "CloseReason", tag = "1")]
    pub reason: i32,
    #[prost(string, tag = "2")]
    pub message: String,
}

#[derive(Clone, PartialEq, Oneof)]
pub enum ControlBody {
    #[prost(message, tag = "1")]
    Hello(ClientHello),
    #[prost(message, tag = "2")]
    Auth(AuthStep),
    #[prost(message, tag = "3")]
    Accept(SessionAccept),
    #[prost(message, tag = "4")]
    Reject(SessionReject),
    #[prost(message, tag = "5")]
    Request(StreamRequest),
    #[prost(message, tag = "6")]
    Config(StreamConfig),
    #[prost(message, tag = "7")]
    Focus(FocusContext),
    #[prost(message, tag = "8")]
    Bye(Goodbye),
    /// Viewer → host (§4.5): follow the path the host labelled `path_id`. Only
    /// meaningful on sessions that came through the rendezvous.
    #[prost(message, tag = "9")]
    PathSwitch(PathSwitch),
    /// Host → viewer (§6.9). Tags from 20 leave room below for the transport.
    #[prost(message, tag = "20")]
    CursorShape(CursorShape),
    #[prost(message, tag = "21")]
    CursorSet(CursorSet),
    #[prost(message, tag = "22")]
    CursorMoved(CursorMoved),
    /// Viewer → host.
    #[prost(message, tag = "23")]
    Audio(AudioControl),
    /// Either way (§4.5): our candidates after a network change. Only on
    /// sessions that came through the rendezvous; checked like any other.
    #[prost(message, tag = "24")]
    Candidates(CandidateUpdate),
    /// Host → viewer: the host's attached display list changed (hotplug or geometry change).
    #[prost(message, tag = "25")]
    DisplaysChanged(DisplaysChanged),
    /// Host → viewer: a stream slot was explicitly closed (e.g. display unplugged, stale
    /// `display_uid`, or viewer `close_stream`), leaving the session and other streams intact.
    #[prost(message, tag = "26")]
    StreamClosed(StreamClosed),
}

/// Host → viewer: updated display topology after hotplug or layout change.
#[derive(Clone, PartialEq, Message)]
pub struct DisplaysChanged {
    #[prost(message, repeated, tag = "1")]
    pub displays: Vec<Display>,
}

/// Host → viewer: an individual stream slot closed without terminating the session.
#[derive(Clone, PartialEq, Message)]
pub struct StreamClosed {
    #[prost(uint32, tag = "1")]
    pub stream_id: u32,
    #[prost(string, tag = "2")]
    pub reason: String,
}

/// §4.5: after a network change, candidates go over the authenticated control
/// stream rather than signaling.
#[derive(Clone, PartialEq, Message)]
pub struct CandidateUpdate {
    #[prost(message, repeated, tag = "1")]
    pub candidates: Vec<nexa_wire::signal::WireCandidate>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ControlMsg {
    #[prost(
        oneof = "ControlBody",
        tags = "1, 2, 3, 4, 5, 6, 7, 8, 9, 20, 21, 22, 23, 24, 25, 26"
    )]
    pub body: Option<ControlBody>,
}

impl From<ControlBody> for ControlMsg {
    fn from(body: ControlBody) -> Self {
        Self { body: Some(body) }
    }
}

#[derive(Clone, PartialEq, Oneof)]
pub enum InputBody {
    #[prost(message, tag = "1")]
    Key(KeyEvent),
    #[prost(message, tag = "2")]
    Button(ButtonEvent),
    #[prost(message, tag = "3")]
    Text(TextInput),
    #[prost(message, tag = "4")]
    Sync(KeyStateSync),
    /// After an agent's action: the host notes when it has got this far, so a look
    /// it asks for next waits for the action (`nexa_session::agent`).
    #[prost(message, tag = "5")]
    Mark(InputMark),
    /// A change of input source on the host, in order with the keys typed after it: the
    /// one the viewer's person switched to, or what a switching key (🌐, 英数, かな) does
    /// there. A host that cannot ignores it.
    #[prost(message, tag = "6")]
    InputSource(InputSourceSelect),
    /// Something the host's system does that keys cannot ask for (a viewer's toolbar
    /// button). A host that cannot, or does not know it, ignores it.
    #[prost(message, tag = "7")]
    System(SystemRequest),
}

#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct SystemRequest {
    #[prost(enumeration = "SystemAction", tag = "1")]
    pub action: i32,
}

/// What [`SystemRequest`] asks of the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Enumeration)]
#[repr(i32)]
pub enum SystemAction {
    /// Lock the screen: Windows' LockWorkStation, the Mac's ⌃⌘Q.
    LockScreen = 0,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct InputSourceSelect {
    /// With `Select`: the macOS input source ID, e.g. `com.apple.keylayout.ABC` or
    /// `com.apple.inputmethod.SCIM.ITABC`.
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(enumeration = "InputSourceAction", tag = "2")]
    pub action: i32,
}

/// What [`InputSourceSelect`] asks of the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Enumeration)]
#[repr(i32)]
pub enum InputSourceAction {
    /// The source named by `id`.
    Select = 0,
    /// The next one, as the host's own 🌐 key does.
    Next = 1,
    /// An English layout (ABC), as 英数 does.
    Ascii = 2,
    /// The Japanese input method, as かな does.
    Japanese = 3,
}

#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct InputMark {
    #[prost(uint64, tag = "1")]
    pub id: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct InputMsg {
    #[prost(oneof = "InputBody", tags = "1, 2, 3, 4, 5, 6, 7")]
    pub body: Option<InputBody>,
}

impl From<InputBody> for InputMsg {
    fn from(body: InputBody) -> Self {
        Self { body: Some(body) }
    }
}

/// QUIC application close codes.
pub mod close {
    pub const NORMAL: u32 = 0;
    pub const REJECTED: u32 = 1;
    pub const HOST_ENDED: u32 = 2;
    pub const VIEWER_ENDED: u32 = 3;
    pub const REPLACED: u32 = 4;
    pub const PIPELINE_FAILED: u32 = 5;
    pub const SHUTDOWN: u32 = 6;

    pub fn for_reason(reason: super::CloseReason) -> u32 {
        use super::CloseReason as R;
        match reason {
            R::Unspecified => NORMAL,
            R::HostEnded => HOST_ENDED,
            R::ViewerEnded => VIEWER_ENDED,
            R::Replaced => REPLACED,
            R::PipelineFailed => PIPELINE_FAILED,
            R::Shutdown => SHUTDOWN,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_round_trip_and_garbage() {
        let m: ControlMsg = ControlBody::Request(StreamRequest {
            mode: nexa_wire::control::Mode::Game as i32,
            fps: 120,
            display: 1,
            quality: StreamQuality::Weak as i32,
            lines: 720,
            window_w: 2560,
            window_h: 1440,
            stream_id: 1,
            close_stream: false,
            scale_x100: 200,
            match_display: true,
            display_uid: 0xDEAD_BEEF_CAFE_BABEu64,
        })
        .into();
        assert_eq!(ControlMsg::decode(m.encode_to_vec().as_slice()).unwrap(), m);
        assert!(ControlMsg::decode(&[0xFFu8; 16][..]).is_err());
    }

    #[test]
    fn cursor_and_audio_messages_round_trip() {
        let bodies = [
            ControlBody::CursorShape(CursorShape {
                id: u64::MAX - 3,
                w: 16,
                h: 24,
                hot_x: -1,
                hot_y: 5,
                png: vec![0x89, b'P', b'N', b'G'],
            }),
            ControlBody::CursorSet(CursorSet {
                id: 42,
                hidden: true,
                display: 1,
            }),
            ControlBody::DisplaysChanged(DisplaysChanged {
                displays: vec![Display {
                    id: 0,
                    x: 0,
                    y: 0,
                    w: 2560,
                    h: 1440,
                    name: "Display 1".into(),
                    refresh_hz: 60,
                    uid: 42,
                    resizable: true,
                    scale_x100: 200,
                }],
            }),
            ControlBody::StreamClosed(StreamClosed {
                stream_id: 1,
                reason: "display unplugged".into(),
            }),
            ControlBody::CursorMoved(CursorMoved {
                x: -10,
                y: 2000,
                display: 1,
            }),
            ControlBody::Audio(AudioControl { enabled: true }),
        ];
        for body in bodies {
            let m = ControlMsg::from(body);
            assert_eq!(ControlMsg::decode(m.encode_to_vec().as_slice()).unwrap(), m);
        }
    }

    /// A host or viewer from before these messages sees an empty envelope, which
    /// `ControlChannel::recv` skips, rather than an error.
    #[test]
    fn unknown_bodies_decode_as_empty() {
        #[derive(Clone, PartialEq, Message)]
        struct Future {
            #[prost(message, optional, tag = "99")]
            x: Option<AudioControl>,
        }
        let bytes = Future {
            x: Some(AudioControl { enabled: true }),
        }
        .encode_to_vec();
        assert_eq!(ControlMsg::decode(bytes.as_slice()).unwrap().body, None);
    }

    #[test]
    fn input_round_trip() {
        let m: InputMsg = InputBody::Key(KeyEvent {
            hid: 7 << 16 | 4,
            down: true,
            repeat: false,
        })
        .into();
        assert_eq!(InputMsg::decode(m.encode_to_vec().as_slice()).unwrap(), m);
    }
}
