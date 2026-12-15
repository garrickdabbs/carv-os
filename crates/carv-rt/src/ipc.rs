//! Typed IPC request/response helpers and the server loop (P3.2).
//!
//! A protocol is a pair of types implementing [`Wire`], which converts a value to and from the
//! fixed-size [`Message`]. A [`Client`] sends a request over a [`Channel`] and decodes the reply;
//! [`serve`] (or the [`server!`](crate::server) macro on the kernel target) receives requests on
//! an [`Endpoint`], runs a handler and replies, using `reply_recv` so each round trip costs one
//! syscall. A request the server cannot decode is answered with [`ERROR_LABEL`]; the client sees
//! it as [`IpcError::Remote`].
//!
//! The transport is abstracted ([`Channel`], [`Endpoint`]) so the logic is tested on the host;
//! `KernelChannel` and `KernelEndpoint` (kernel target only) call the real syscalls.
//!
//! ```ignore
//! carv_rt::server!(slot, |_badge, req: EchoRequest| EchoReply(req.0));
//! ```

use carv_abi::Message;

use crate::error::{Result, SysError};

/// Reply label that reports "the server could not decode the request".
pub const ERROR_LABEL: u64 = u64::MAX;

/// Sender identity and label of a received message; the payload is in the caller's buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Received {
    /// The badge of the sender's endpoint capability.
    pub badge: u64,
    /// The message label.
    pub label: u64,
}

/// A value that can be carried by one IPC [`Message`].
pub trait Wire: Sized {
    /// Builds the message for this value (label, words and capabilities).
    fn encode(&self) -> Message;
    /// Reads a value back; `None` if the label or payload does not describe one.
    fn decode(message: &Message) -> Option<Self>;
}

/// Why a typed request failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpcError {
    /// The syscall failed.
    Sys(SysError),
    /// The server did not understand the request ([`ERROR_LABEL`]).
    Remote,
    /// The reply did not decode as the expected response type.
    BadReply,
}

impl From<SysError> for IpcError {
    fn from(e: SysError) -> Self {
        Self::Sys(e)
    }
}

/// The client side of a transport: send a message and block for the reply.
pub trait Channel {
    /// Sends `message` and replaces it with the reply.
    fn call(&mut self, message: &mut Message) -> Result<()>;
}

/// The server side of a transport.
pub trait Endpoint {
    /// Blocks for a message and stores it in `message`.
    fn recv(&mut self, message: &mut Message) -> Result<Received>;
    /// Replies with `message`, then blocks for the next message, which replaces it.
    fn reply_recv(&mut self, message: &mut Message) -> Result<Received>;
}

/// Typed requests over a [`Channel`].
#[derive(Debug)]
pub struct Client<C: Channel> {
    channel: C,
}

impl<C: Channel> Client<C> {
    /// Wraps `channel`.
    pub const fn new(channel: C) -> Self {
        Self { channel }
    }

    /// Sends `request` and decodes the reply as `Resp`.
    pub fn request<Req: Wire, Resp: Wire>(
        &mut self,
        request: &Req,
    ) -> core::result::Result<Resp, IpcError> {
        let mut message = request.encode();
        self.channel.call(&mut message)?;
        if message.label == ERROR_LABEL {
            return Err(IpcError::Remote);
        }
        Resp::decode(&message).ok_or(IpcError::BadReply)
    }
}

/// Runs a server: receives requests as `Req`, passes each with its sender's badge to `handler`
/// and replies with the `Resp` it returns. Returns only when the endpoint fails.
pub fn serve<E, Req, Resp, H>(endpoint: &mut E, mut handler: H) -> SysError
where
    E: Endpoint,
    Req: Wire,
    Resp: Wire,
    H: FnMut(u64, Req) -> Resp,
{
    let mut message = Message::default();
    let mut received = match endpoint.recv(&mut message) {
        Ok(r) => r,
        Err(e) => return e,
    };
    loop {
        message = match Req::decode(&message) {
            Some(request) => handler(received.badge, request).encode(),
            None => Message {
                label: ERROR_LABEL,
                ..Message::default()
            },
        };
        received = match endpoint.reply_recv(&mut message) {
            Ok(r) => r,
            Err(e) => return e,
        };
    }
}

#[cfg(target_os = "none")]
pub use target::{KernelChannel, KernelEndpoint};

#[cfg(target_os = "none")]
mod target {
    use carv_abi::Message;

    use super::{Channel, Endpoint, Received};
    use crate::error::Result;
    use crate::sys;

    /// A [`Channel`] over the `call` syscall on an endpoint capability slot.
    #[derive(Clone, Copy, Debug)]
    pub struct KernelChannel(pub u64);

    impl super::Channel for KernelChannel {
        fn call(&mut self, message: &mut Message) -> Result<()> {
            sys::call(self.0, message).map(|_| ())
        }
    }

    /// An [`Endpoint`] over the `recv`/`reply_recv` syscalls on an endpoint capability slot.
    #[derive(Clone, Copy, Debug)]
    pub struct KernelEndpoint(pub u64);

    impl Endpoint for KernelEndpoint {
        fn recv(&mut self, message: &mut Message) -> Result<Received> {
            sys::recv(self.0, message)
        }

        fn reply_recv(&mut self, message: &mut Message) -> Result<Received> {
            sys::reply_recv(self.0, message)
        }
    }

    const _: fn() = || {
        fn is_channel<T: Channel>() {}
        is_channel::<KernelChannel>();
    };
}

/// Runs a server loop on the endpoint capability in slot `$slot`: `server!(slot, |badge, req:
/// Req| -> Resp { .. })`. Never returns normally; evaluates to the [`SysError`] that stopped it.
/// Available on the kernel target only.
#[macro_export]
macro_rules! server {
    ($slot:expr, $handler:expr) => {
        $crate::ipc::serve(&mut $crate::ipc::KernelEndpoint($slot), $handler)
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::check;
    use std::collections::VecDeque;

    const ECHO: u64 = 0x100;

    #[derive(Debug, PartialEq, Eq)]
    struct EchoRequest(u64, u64);
    #[derive(Debug, PartialEq, Eq)]
    struct EchoReply(u64, u64);

    fn pack(label: u64, a: u64, b: u64) -> Message {
        let mut m = Message {
            label,
            info: carv_abi::MessageInfo::new(2, 0).unwrap(),
            ..Message::default()
        };
        m.words[0] = a;
        m.words[1] = b;
        m
    }

    fn unpack(m: &Message, label: u64) -> Option<(u64, u64)> {
        (m.label == label && m.info.words() == 2).then(|| (m.words[0], m.words[1]))
    }

    impl Wire for EchoRequest {
        fn encode(&self) -> Message {
            pack(ECHO, self.0, self.1)
        }
        fn decode(m: &Message) -> Option<Self> {
            unpack(m, ECHO).map(|(a, b)| Self(a, b))
        }
    }

    impl Wire for EchoReply {
        fn encode(&self) -> Message {
            pack(ECHO + 1, self.0, self.1)
        }
        fn decode(m: &Message) -> Option<Self> {
            unpack(m, ECHO + 1).map(|(a, b)| Self(a, b))
        }
    }

    /// Loopback: requests queue up for the server; replies queue up for the client.
    #[derive(Default)]
    struct Loopback {
        requests: VecDeque<(u64, Message)>,
        replies: VecDeque<Message>,
    }

    impl Endpoint for Loopback {
        fn recv(&mut self, message: &mut Message) -> Result<Received> {
            let (badge, m) = self.requests.pop_front().ok_or(check(1).unwrap_err())?;
            *message = m;
            Ok(Received {
                badge,
                label: m.label,
            })
        }
        fn reply_recv(&mut self, message: &mut Message) -> Result<Received> {
            self.replies.push_back(*message);
            self.recv(message)
        }
    }

    /// A client whose `call` runs the server until it has answered, on the same loopback.
    struct Direct<'a>(&'a mut Loopback, u64);

    impl Channel for Direct<'_> {
        fn call(&mut self, message: &mut Message) -> Result<()> {
            self.0.requests.push_back((self.1, *message));
            let err = serve(self.0, |badge, EchoRequest(a, b)| EchoReply(a + badge, b));
            assert_eq!(err.code(), 1, "the server stops once the queue is empty");
            *message = self.0.replies.pop_back().unwrap();
            Ok(())
        }
    }

    #[test]
    fn echo_round_trip_carries_badge_and_payload() {
        let mut lo = Loopback::default();
        let mut client = Client::new(Direct(&mut lo, 5));
        let reply: EchoReply = client.request(&EchoRequest(10, 20)).unwrap();
        assert_eq!(reply, EchoReply(15, 20));
    }

    #[test]
    fn undecodable_request_gets_an_error_label() {
        let mut lo = Loopback::default();
        lo.requests.push_back((0, pack(7, 1, 2)));
        serve(&mut lo, |_, EchoRequest(a, b)| EchoReply(a, b));
        assert_eq!(lo.replies.pop_front().unwrap().label, ERROR_LABEL);
    }

    #[test]
    fn client_reports_remote_and_bad_replies() {
        struct Fixed(Message);
        impl Channel for Fixed {
            fn call(&mut self, m: &mut Message) -> Result<()> {
                *m = self.0;
                Ok(())
            }
        }
        let mut remote = Client::new(Fixed(Message {
            label: ERROR_LABEL,
            ..Message::default()
        }));
        assert_eq!(
            remote.request::<EchoRequest, EchoReply>(&EchoRequest(1, 2)),
            Err(IpcError::Remote)
        );
        let mut bad = Client::new(Fixed(pack(3, 1, 2)));
        assert_eq!(
            bad.request::<EchoRequest, EchoReply>(&EchoRequest(1, 2)),
            Err(IpcError::BadReply)
        );
    }
}
