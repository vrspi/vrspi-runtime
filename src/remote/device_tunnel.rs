//! The device side of the browser-access tunnel, protocol core.
//!
//! Contract: `.local/prd/vrspi-browser-connect.md`, "Spec v2". The Vrspi server
//! keeps one outbound WebSocket to the relay, and every browser session the
//! relay starts becomes a stream inside it that ends at this machine's own
//! client socket. Nothing here touches the network: it is the message format,
//! flow control, stream bookkeeping and the decisions about closing and
//! reconnecting, so every rule in the spec can be tested directly.

use std::collections::HashMap;
use std::time::Duration;

/// Largest DATA payload this side sends. Header (5 bytes) + payload fits one
/// 64 KiB WebSocket frame, which is how tungstenite writes a Binary message.
pub(crate) const MAX_SEND_DATA: usize = 65_531;
/// Largest DATA payload accepted from the relay.
pub(crate) const MAX_RECV_DATA: usize = 65_536;
/// Largest whole message accepted.
pub(crate) const MAX_MESSAGE: usize = 5 + MAX_RECV_DATA;
/// Initial and maximum credit per stream and direction.
pub(crate) const STREAM_CREDIT: u32 = 262_144;
/// Streams open at once on one tunnel.
pub(crate) const MAX_STREAMS: usize = 8;
/// How often the device pings.
pub(crate) const PING_INTERVAL: Duration = Duration::from_secs(20);
/// Silence after which the device gives up on the tunnel and reconnects.
pub(crate) const SILENCE_LIMIT: Duration = Duration::from_secs(60);

const OPEN: u8 = 1;
const OPEN_OK: u8 = 2;
const OPEN_FAIL: u8 = 3;
const DATA: u8 = 4;
const WINDOW: u8 = 5;
const CLOSE: u8 = 6;

/// Why the device refused a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpenFail {
    /// The local Vrspi server could not be reached.
    ServerNotRunning = 1,
    /// Too many streams are open.
    StreamLimit = 2,
}

/// Why a stream ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloseReason {
    Normal = 0,
    LocalClosed = 1,
    Protocol = 2,
    FlowControl = 3,
}

impl CloseReason {
    fn from_byte(byte: u8) -> Self {
        match byte {
            0 => Self::Normal,
            1 => Self::LocalClosed,
            3 => Self::FlowControl,
            _ => Self::Protocol,
        }
    }
}

/// One tunnel message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Frame {
    Open { stream: u32 },
    OpenOk { stream: u32 },
    OpenFail { stream: u32, reason: OpenFail },
    Data { stream: u32, bytes: Vec<u8> },
    Window { stream: u32, increment: u32 },
    Close { stream: u32, reason: CloseReason },
}

/// A message the tunnel cannot accept. Each maps to a WebSocket close code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameError {
    /// Malformed or unknown: close 4400.
    Protocol,
    /// Larger than the limits: close 4413.
    TooLarge,
}

impl FrameError {
    pub(crate) fn close_code(self) -> u16 {
        match self {
            Self::Protocol => 4400,
            Self::TooLarge => 4413,
        }
    }
}

impl Frame {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let (kind, stream, tail): (u8, u32, Vec<u8>) = match self {
            Self::Open { stream } => (OPEN, *stream, Vec::new()),
            Self::OpenOk { stream } => (OPEN_OK, *stream, Vec::new()),
            Self::OpenFail { stream, reason } => (OPEN_FAIL, *stream, vec![*reason as u8]),
            Self::Data { stream, bytes } => (DATA, *stream, bytes.clone()),
            Self::Window { stream, increment } => {
                (WINDOW, *stream, increment.to_be_bytes().to_vec())
            }
            Self::Close { stream, reason } => (CLOSE, *stream, vec![*reason as u8]),
        };
        let mut out = Vec::with_capacity(5 + tail.len());
        out.push(kind);
        out.extend_from_slice(&stream.to_be_bytes());
        out.extend_from_slice(&tail);
        out
    }

    /// Parses one Binary message from the relay.
    pub(crate) fn decode(message: &[u8]) -> Result<Self, FrameError> {
        if message.len() > MAX_MESSAGE {
            return Err(FrameError::TooLarge);
        }
        let (&kind, rest) = message.split_first().ok_or(FrameError::Protocol)?;
        let stream_bytes: [u8; 4] = rest
            .get(..4)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or(FrameError::Protocol)?;
        let stream = u32::from_be_bytes(stream_bytes);
        if stream == 0 {
            return Err(FrameError::Protocol);
        }
        let payload = &rest[4..];
        let frame = match kind {
            OPEN if payload.is_empty() => Self::Open { stream },
            OPEN_OK if payload.is_empty() => Self::OpenOk { stream },
            OPEN_FAIL => match payload {
                [1] => Self::OpenFail {
                    stream,
                    reason: OpenFail::ServerNotRunning,
                },
                [2] => Self::OpenFail {
                    stream,
                    reason: OpenFail::StreamLimit,
                },
                _ => return Err(FrameError::Protocol),
            },
            DATA if !payload.is_empty() => Self::Data {
                stream,
                bytes: payload.to_vec(),
            },
            WINDOW => {
                let bytes: [u8; 4] = payload.try_into().map_err(|_| FrameError::Protocol)?;
                Self::Window {
                    stream,
                    increment: u32::from_be_bytes(bytes),
                }
            }
            CLOSE => match payload {
                [reason] => Self::Close {
                    stream,
                    reason: CloseReason::from_byte(*reason),
                },
                _ => return Err(FrameError::Protocol),
            },
            _ => return Err(FrameError::Protocol),
        };
        Ok(frame)
    }
}

/// Splits bytes read from the local socket into DATA frames this side may send.
pub(crate) fn data_frames(stream: u32, bytes: &[u8]) -> impl Iterator<Item = Frame> + '_ {
    bytes.chunks(MAX_SEND_DATA).map(move |chunk| Frame::Data {
        stream,
        bytes: chunk.to_vec(),
    })
}

/// Credit one side holds for one direction of one stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Credit(u32);

impl Default for Credit {
    fn default() -> Self {
        Self(STREAM_CREDIT)
    }
}

impl Credit {
    #[cfg(test)]
    pub(crate) fn available(self) -> u32 {
        self.0
    }

    /// Spends credit for `len` bytes; `false` if that is more than is held.
    pub(crate) fn spend(&mut self, len: usize) -> bool {
        match u32::try_from(len)
            .ok()
            .and_then(|len| self.0.checked_sub(len))
        {
            Some(left) => {
                self.0 = left;
                true
            }
            None => false,
        }
    }

    /// Adds a WINDOW increment. Zero, or a total above the per-stream maximum,
    /// is a flow-control violation [R5].
    pub(crate) fn grant(&mut self, increment: u32) -> bool {
        match self.0.checked_add(increment) {
            Some(total) if increment > 0 && total <= STREAM_CREDIT => {
                self.0 = total;
                true
            }
            _ => false,
        }
    }
}

/// Flow-control state of one stream on the device side.
#[derive(Debug, Default)]
pub(crate) struct StreamState {
    /// What the device may still send to the relay.
    pub send: Credit,
    /// What the relay may still send to the device.
    pub recv: Credit,
    /// Bytes received and written to the local socket, not yet returned as WINDOW.
    pub consumed: u32,
}

/// What to do after a frame from the relay arrives.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reaction {
    /// Connect to the local client socket for this stream, then answer.
    OpenLocal { stream: u32 },
    /// Refuse the stream right away.
    Reply(Frame),
    /// Write these bytes to the stream's local socket.
    Deliver { stream: u32, bytes: Vec<u8> },
    /// The relay granted `increment` more bytes of sending credit.
    MaySend { stream: u32, increment: u32 },
    /// End the stream's local socket; `reply` is sent to the relay first.
    Drop { stream: u32, reply: Option<Frame> },
    /// Nothing to do.
    Ignore,
}

/// Streams of one tunnel, and the rules for each relay frame.
#[derive(Debug, Default)]
pub(crate) struct Streams {
    open: HashMap<u32, StreamState>,
    highest_seen: u32,
}

impl Streams {
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.open.len()
    }

    pub(crate) fn get_mut(&mut self, stream: u32) -> Option<&mut StreamState> {
        self.open.get_mut(&stream)
    }

    /// Forgets a stream that ended on this side.
    pub(crate) fn remove(&mut self, stream: u32) {
        self.open.remove(&stream);
    }

    /// Applies one frame from the relay.
    pub(crate) fn on_frame(&mut self, frame: Frame) -> Reaction {
        match frame {
            Frame::Open { stream } => {
                // Ids only grow and are never reused within one tunnel.
                if stream <= self.highest_seen {
                    return Reaction::Reply(Frame::Close {
                        stream,
                        reason: CloseReason::Protocol,
                    });
                }
                self.highest_seen = stream;
                if self.open.len() >= MAX_STREAMS {
                    return Reaction::Reply(Frame::OpenFail {
                        stream,
                        reason: OpenFail::StreamLimit,
                    });
                }
                self.open.insert(stream, StreamState::default());
                Reaction::OpenLocal { stream }
            }
            Frame::Data { stream, bytes } => {
                let Some(state) = self.open.get_mut(&stream) else {
                    return Reaction::Reply(Frame::Close {
                        stream,
                        reason: CloseReason::Protocol,
                    });
                };
                if bytes.len() > MAX_RECV_DATA || !state.recv.spend(bytes.len()) {
                    self.open.remove(&stream);
                    return Reaction::Drop {
                        stream,
                        reply: Some(Frame::Close {
                            stream,
                            reason: CloseReason::FlowControl,
                        }),
                    };
                }
                Reaction::Deliver { stream, bytes }
            }
            Frame::Window { stream, increment } => {
                let Some(state) = self.open.get_mut(&stream) else {
                    return Reaction::Reply(Frame::Close {
                        stream,
                        reason: CloseReason::Protocol,
                    });
                };
                if !state.send.grant(increment) {
                    self.open.remove(&stream);
                    return Reaction::Drop {
                        stream,
                        reply: Some(Frame::Close {
                            stream,
                            reason: CloseReason::FlowControl,
                        }),
                    };
                }
                Reaction::MaySend { stream, increment }
            }
            Frame::Close { stream, .. } => {
                if self.open.remove(&stream).is_some() {
                    Reaction::Drop {
                        stream,
                        reply: None,
                    }
                } else {
                    Reaction::Ignore
                }
            }
            // Only the device sends these; from the relay they are a protocol error.
            Frame::OpenOk { stream } | Frame::OpenFail { stream, .. } => {
                Reaction::Reply(Frame::Close {
                    stream,
                    reason: CloseReason::Protocol,
                })
            }
        }
    }

    /// Records that `len` received bytes reached the local socket, and returns
    /// the WINDOW to send once half the credit has been used, so the relay
    /// never stalls waiting and WINDOW messages stay few.
    pub(crate) fn consumed(&mut self, stream: u32, len: usize) -> Option<Frame> {
        let state = self.open.get_mut(&stream)?;
        state.consumed = state
            .consumed
            .saturating_add(u32::try_from(len).unwrap_or(u32::MAX));
        if state.consumed < STREAM_CREDIT / 2 {
            return None;
        }
        let increment = state.consumed;
        state.consumed = 0;
        state
            .recv
            .grant(increment)
            .then_some(Frame::Window { stream, increment })
    }
}

/// What the device shows about browser access. A runtime fact of the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Status {
    Off,
    Connecting,
    Online,
    /// The relay refused this device's token (4401). Needs `vrspi device connect`.
    Revoked,
    /// Another Vrspi took over this device's tunnel (4409). Shown as a warning:
    /// if it was not the user, the token has leaked [R7].
    Replaced,
    /// The relay wants a newer Vrspi (4426 or HTTP 426).
    UpdateRequired,
    Error(String),
}

impl Status {
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Connecting => "connecting",
            Self::Online => "online",
            Self::Revoked => "revoked",
            Self::Replaced => "replaced",
            Self::UpdateRequired => "update_required",
            Self::Error(_) => "error",
        }
    }

    pub(crate) fn sentence(&self) -> String {
        match self {
            Self::Off => "Browser access is off.".into(),
            Self::Connecting => "Connecting to app.vrspi.com.".into(),
            Self::Online => "Online: open app.vrspi.com to use this machine.".into(),
            Self::Revoked => {
                "Browser access was turned off for this machine. Run `vrspi device connect` to turn it back on.".into()
            }
            Self::Replaced => {
                "Browser access moved to another Vrspi using this machine's key. If that was not you, run `vrspi device connect` here to replace the key.".into()
            }
            Self::UpdateRequired => "app.vrspi.com needs a newer Vrspi. Run `vrspi update`.".into(),
            Self::Error(detail) => format!("Browser access is not connected: {detail}"),
        }
    }
}

/// What to do after the tunnel ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AfterClose {
    Reconnect,
    Stop(Status),
}

/// The spec's close-code table (section 5).
///
/// `just_registered` covers interface note (1) from the relay: registering
/// again rotates the token and closes the old tunnel with 4401, which is then
/// expected and must not stop the new token from connecting.
pub(crate) fn after_close(code: Option<u16>, just_registered: bool) -> AfterClose {
    match code {
        Some(4401) if just_registered => AfterClose::Reconnect,
        Some(4401) => AfterClose::Stop(Status::Revoked),
        Some(4409) => AfterClose::Stop(Status::Replaced),
        Some(4426) => AfterClose::Stop(Status::UpdateRequired),
        _ => AfterClose::Reconnect,
    }
}

/// The decision for an HTTP refusal before the upgrade.
pub(crate) fn after_refusal(http_status: u16) -> AfterClose {
    match http_status {
        401 => AfterClose::Stop(Status::Revoked),
        426 => AfterClose::Stop(Status::UpdateRequired),
        _ => AfterClose::Reconnect,
    }
}

/// Reconnect delays: 1 s doubling to 60 s with full jitter, reset after a
/// minute of healthy tunnel.
#[derive(Debug, Clone, Default)]
pub(crate) struct Backoff {
    attempt: u32,
}

pub(crate) const BACKOFF_START: Duration = Duration::from_secs(1);
pub(crate) const BACKOFF_CAP: Duration = Duration::from_secs(60);
pub(crate) const HEALTHY_RESET: Duration = Duration::from_secs(60);

impl Backoff {
    /// The upper bound of the next delay, before jitter.
    pub(crate) fn ceiling(&self) -> Duration {
        let factor = 1u32.checked_shl(self.attempt.min(16)).unwrap_or(u32::MAX);
        BACKOFF_START.saturating_mul(factor).min(BACKOFF_CAP)
    }

    /// The next delay. `unit` is a uniform random number in `[0, 1)`.
    pub(crate) fn next(&mut self, unit: f64) -> Duration {
        let ceiling = self.ceiling();
        self.attempt = self.attempt.saturating_add(1);
        ceiling.mul_f64(unit.clamp(0.0, 1.0))
    }

    /// Called when a tunnel ends after `lasted`: long enough resets the backoff.
    pub(crate) fn tunnel_ended(&mut self, lasted: Duration) {
        if lasted >= HEALTHY_RESET {
            self.attempt = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_frame_round_trips() {
        let frames = [
            Frame::Open { stream: 1 },
            Frame::OpenOk { stream: 2 },
            Frame::OpenFail {
                stream: 3,
                reason: OpenFail::ServerNotRunning,
            },
            Frame::OpenFail {
                stream: 3,
                reason: OpenFail::StreamLimit,
            },
            Frame::Data {
                stream: 4,
                bytes: b"ls\r".to_vec(),
            },
            Frame::Window {
                stream: 5,
                increment: 4096,
            },
            Frame::Close {
                stream: 6,
                reason: CloseReason::LocalClosed,
            },
        ];
        for frame in frames {
            assert_eq!(Frame::decode(&frame.encode()), Ok(frame));
        }
    }

    #[test]
    fn the_wire_layout_matches_the_spec() {
        // type u8, stream_id u32 big-endian, payload.
        assert_eq!(
            Frame::Window {
                stream: 0x0102_0304,
                increment: 7
            }
            .encode(),
            vec![5, 1, 2, 3, 4, 0, 0, 0, 7]
        );
    }

    #[test]
    fn malformed_messages_are_protocol_errors() {
        for bad in [
            &[][..],
            &[4, 0, 0, 0][..],          // short header
            &[9, 0, 0, 0, 1][..],       // unknown type
            &[1, 0, 0, 0, 0][..],       // stream 0
            &[1, 0, 0, 0, 1, 9][..],    // OPEN with payload
            &[4, 0, 0, 0, 1][..],       // empty DATA
            &[5, 0, 0, 0, 1, 0, 0][..], // short WINDOW
            &[6, 0, 0, 0, 1][..],       // CLOSE without reason
            &[3, 0, 0, 0, 1, 7][..],    // unknown OPEN_FAIL reason
        ] {
            assert_eq!(Frame::decode(bad), Err(FrameError::Protocol), "{bad:?}");
        }
        assert_eq!(FrameError::Protocol.close_code(), 4400);
    }

    #[test]
    fn an_oversized_message_is_refused_with_4413() {
        let mut message = vec![4, 0, 0, 0, 1];
        message.resize(MAX_MESSAGE + 1, b'x');
        assert_eq!(Frame::decode(&message), Err(FrameError::TooLarge));
        assert_eq!(FrameError::TooLarge.close_code(), 4413);
        // The largest legal message still parses.
        message.truncate(MAX_MESSAGE);
        assert!(Frame::decode(&message).is_ok());
    }

    #[test]
    fn sent_data_always_fits_one_websocket_frame() {
        let bytes = vec![b'a'; MAX_SEND_DATA * 2 + 10];
        let frames: Vec<_> = data_frames(9, &bytes).collect();
        assert_eq!(frames.len(), 3);
        for frame in &frames {
            assert!(frame.encode().len() <= 64 * 1024);
        }
    }

    #[test]
    fn window_must_be_positive_and_stay_under_the_maximum() {
        let mut credit = Credit::default();
        assert!(!credit.grant(1), "already at the maximum");
        assert!(credit.spend(1000));
        assert!(!credit.grant(0), "zero increment is a violation");
        assert!(!credit.grant(u32::MAX), "overflow is a violation");
        assert!(credit.grant(1000));
        assert_eq!(credit.available(), STREAM_CREDIT);
        assert!(!credit.spend(STREAM_CREDIT as usize + 1));
    }

    #[test]
    fn a_new_stream_opens_locally_and_ids_are_never_reused() {
        let mut streams = Streams::default();
        assert_eq!(
            streams.on_frame(Frame::Open { stream: 1 }),
            Reaction::OpenLocal { stream: 1 }
        );
        streams.remove(1);
        assert_eq!(
            streams.on_frame(Frame::Open { stream: 1 }),
            Reaction::Reply(Frame::Close {
                stream: 1,
                reason: CloseReason::Protocol
            })
        );
    }

    #[test]
    fn a_ninth_stream_is_refused() {
        let mut streams = Streams::default();
        for id in 1..=MAX_STREAMS as u32 {
            assert_eq!(
                streams.on_frame(Frame::Open { stream: id }),
                Reaction::OpenLocal { stream: id }
            );
        }
        assert_eq!(
            streams.on_frame(Frame::Open { stream: 99 }),
            Reaction::Reply(Frame::OpenFail {
                stream: 99,
                reason: OpenFail::StreamLimit
            })
        );
    }

    #[test]
    fn data_beyond_credit_closes_only_that_stream() {
        let mut streams = Streams::default();
        streams.on_frame(Frame::Open { stream: 1 });
        streams.on_frame(Frame::Open { stream: 2 });
        let chunk = vec![0u8; MAX_RECV_DATA];
        for _ in 0..(STREAM_CREDIT as usize / MAX_RECV_DATA) {
            assert!(matches!(
                streams.on_frame(Frame::Data {
                    stream: 1,
                    bytes: chunk.clone()
                }),
                Reaction::Deliver { .. }
            ));
        }
        assert_eq!(
            streams.on_frame(Frame::Data {
                stream: 1,
                bytes: vec![1]
            }),
            Reaction::Drop {
                stream: 1,
                reply: Some(Frame::Close {
                    stream: 1,
                    reason: CloseReason::FlowControl
                })
            }
        );
        assert_eq!(streams.len(), 1, "stream 2 is unaffected");
    }

    #[test]
    fn consumed_bytes_are_returned_as_window_at_half_credit() {
        let mut streams = Streams::default();
        streams.on_frame(Frame::Open { stream: 1 });
        let half = STREAM_CREDIT as usize / 2;
        let chunk = vec![0u8; half];
        for part in chunk.chunks(MAX_RECV_DATA) {
            streams.on_frame(Frame::Data {
                stream: 1,
                bytes: part.to_vec(),
            });
        }
        assert_eq!(streams.consumed(1, half - 1), None);
        assert_eq!(
            streams.consumed(1, 1),
            Some(Frame::Window {
                stream: 1,
                increment: half as u32
            })
        );
    }

    #[test]
    fn frames_for_unknown_streams_close_that_id_and_keep_the_tunnel() {
        let mut streams = Streams::default();
        let expected = Reaction::Reply(Frame::Close {
            stream: 7,
            reason: CloseReason::Protocol,
        });
        assert_eq!(
            streams.on_frame(Frame::Data {
                stream: 7,
                bytes: vec![1]
            }),
            expected
        );
        assert_eq!(
            streams.on_frame(Frame::Window {
                stream: 7,
                increment: 1
            }),
            expected
        );
        assert_eq!(
            streams.on_frame(Frame::Close {
                stream: 7,
                reason: CloseReason::Normal
            }),
            Reaction::Ignore
        );
    }

    #[test]
    fn close_codes_follow_the_spec_table() {
        assert_eq!(after_close(Some(1000), false), AfterClose::Reconnect);
        assert_eq!(after_close(Some(1001), false), AfterClose::Reconnect);
        assert_eq!(after_close(Some(4400), false), AfterClose::Reconnect);
        assert_eq!(after_close(Some(4413), false), AfterClose::Reconnect);
        assert_eq!(after_close(None, false), AfterClose::Reconnect);
        assert_eq!(
            after_close(Some(4401), false),
            AfterClose::Stop(Status::Revoked)
        );
        assert_eq!(
            after_close(Some(4409), false),
            AfterClose::Stop(Status::Replaced)
        );
        assert_eq!(
            after_close(Some(4426), false),
            AfterClose::Stop(Status::UpdateRequired)
        );
        assert_eq!(after_refusal(401), AfterClose::Stop(Status::Revoked));
        assert_eq!(after_refusal(426), AfterClose::Stop(Status::UpdateRequired));
        assert_eq!(after_refusal(429), AfterClose::Reconnect);
        assert_eq!(after_refusal(503), AfterClose::Reconnect);
    }

    #[test]
    fn re_registering_does_not_stop_the_new_token() {
        // The relay closes the old tunnel with 4401 when connect rotates the token.
        assert_eq!(after_close(Some(4401), true), AfterClose::Reconnect);
    }

    #[test]
    fn a_replaced_tunnel_is_a_visible_warning_not_off() {
        assert_eq!(Status::Replaced.label(), "replaced");
        assert!(Status::Replaced.sentence().contains("If that was not you"));
    }

    #[test]
    fn backoff_doubles_to_a_minute_and_resets_after_a_healthy_tunnel() {
        let mut backoff = Backoff::default();
        let ceilings: Vec<u64> = (0..9)
            .map(|_| {
                let ceiling = backoff.ceiling().as_secs();
                backoff.next(0.5);
                ceiling
            })
            .collect();
        assert_eq!(ceilings, vec![1, 2, 4, 8, 16, 32, 60, 60, 60]);
        // Full jitter: the delay is anywhere from zero to the ceiling.
        assert_eq!(backoff.clone().next(0.0), Duration::ZERO);
        assert_eq!(backoff.clone().next(1.0), BACKOFF_CAP);
        backoff.tunnel_ended(Duration::from_secs(5));
        assert_eq!(
            backoff.ceiling(),
            BACKOFF_CAP,
            "a short tunnel keeps backing off"
        );
        backoff.tunnel_ended(HEALTHY_RESET);
        assert_eq!(backoff.ceiling(), BACKOFF_START);
    }
}
