//! IPC helper layer (P3.2): typed requests and responses and a server loop.
//!
//! A protocol is a pair of types implementing [`Wire`], which are packed into a
//! [`carv_abi::Message`] (the label is the operation, the words the arguments). A client sends a
//! request with [`call`] and gets a typed response; a server implements [`Handler`] (or passes a
//! closure to [`serve!`](crate::serve)) and runs [`serve`], which receives, dispatches and replies
//! with `reply_recv` until the endpoint fails.
//!
//! The kernel is reached through the [`Endpoint`] trait, implemented by `CapEndpoint` (an endpoint
//! capability slot, `target_os = "none"` only), so the pure logic is unit-tested on the host with
//! in-memory endpoints. The encoding is an ordinary IPC protocol, not part of the frozen ABI.
//!
//! The label [`BAD_REQUEST`] is reserved: a server answers a request that [`Wire::decode`]
//! rejects with it, and [`call`] turns it into [`IpcError::BadRequest`].
//!
//! ```ignore
//! struct Ping(u64);
//! impl Wire for Ping { /* label 1, one word */ }
//!
//! carv_rt::serve!(CapEndpoint(SLOT), |_badge, req: Ping| -> Ping { Ping(req.0) });
//! let reply: Ping = carv_rt::ipc::call(&mut CapEndpoint(SLOT), &Ping(7))?;
//! ```

use carv_abi::Message;

use crate::error::{Received, SysError};

/// Reply label a server uses for a request it could not decode.
pub const BAD_REQUEST: u64 = u64::MAX;

/// A value that travels in one IPC message.
pub trait Wire: Sized {
    /// Packs the value into a message.
    fn encode(&self) -> Message;
    /// Unpacks a message, or returns `None` if the label or counts are not this type's.
    fn decode(message: &Message) -> Option<Self>;
}

/// Why a typed call failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpcError {
    /// The kernel refused the operation.
    Sys(SysError),
    /// The server could not decode the request.
    BadRequest,
    /// The reply could not be decoded as the expected response type.
    BadReply,
}

impl From<SysError> for IpcError {
    fn from(error: SysError) -> Self {
        Self::Sys(error)
    }
}

/// The IPC operations the helpers need; implemented by `CapEndpoint` and by test doubles.
pub trait Endpoint {
    /// Sends `message` and blocks for the reply, which replaces it.
    fn call(&mut self, message: &mut Message) -> Result<(), SysError>;
    /// Blocks for a message, which replaces `message`.
    fn recv(&mut self, message: &mut Message) -> Result<Received, SysError>;
    /// Replies with `message` to the last caller, then blocks for the next message.
    fn reply_recv(&mut self, message: &mut Message) -> Result<Received, SysError>;
}

/// Serves one protocol: turns each decoded request into a response.
pub trait Handler {
    /// The request type.
    type Request: Wire;
    /// The response type.
    type Response: Wire;
    /// Handles `request` from the client whose endpoint capability carries `badge`.
    fn handle(&mut self, badge: u64, request: Self::Request) -> Self::Response;
}

/// Sends `request` over `endpoint` and decodes the typed response.
pub fn call<E: Endpoint, Q: Wire, R: Wire>(endpoint: &mut E, request: &Q) -> Result<R, IpcError> {
    let mut message = request.encode();
    endpoint.call(&mut message)?;
    if message.label == BAD_REQUEST {
        return Err(IpcError::BadRequest);
    }
    R::decode(&message).ok_or(IpcError::BadReply)
}

/// Turns the received `message` into the reply in place.
fn dispatch<H: Handler>(handler: &mut H, badge: u64, message: &mut Message) {
    *message = match H::Request::decode(message) {
        Some(request) => handler.handle(badge, request).encode(),
        None => Message {
            label: BAD_REQUEST,
            ..Message::default()
        },
    };
}

/// Runs the server loop: `recv`, then handle and `reply_recv` forever. Returns the error that
/// ended the loop (for example the endpoint being destroyed).
pub fn serve<E: Endpoint, H: Handler>(endpoint: &mut E, handler: &mut H) -> SysError {
    let mut message = Message::default();
    let mut received = match endpoint.recv(&mut message) {
        Ok(received) => received,
        Err(e) => return e,
    };
    loop {
        dispatch(handler, received.badge, &mut message);
        received = match endpoint.reply_recv(&mut message) {
            Ok(received) => received,
            Err(e) => return e,
        };
    }
}

/// Adapts a closure to [`Handler`]; see [`serve_fn`].
struct FnHandler<Q, R, F>(F, core::marker::PhantomData<fn(Q) -> R>);

impl<Q: Wire, R: Wire, F: FnMut(u64, Q) -> R> Handler for FnHandler<Q, R, F> {
    type Request = Q;
    type Response = R;
    fn handle(&mut self, badge: u64, request: Q) -> R {
        (self.0)(badge, request)
    }
}

/// [`serve`] with a closure `|badge, request| response` as the handler.
pub fn serve_fn<Q: Wire, R: Wire, E: Endpoint>(
    endpoint: &mut E,
    handler: impl FnMut(u64, Q) -> R,
) -> SysError {
    serve(endpoint, &mut FnHandler(handler, core::marker::PhantomData))
}

/// Runs a server loop on an endpoint with an inline handler:
/// `serve!(&mut endpoint, |badge, request: Request| -> Response { .. })`. Evaluates to the
/// [`SysError`](crate::SysError) that ended the loop.
#[macro_export]
macro_rules! serve {
    ($endpoint:expr, |$badge:pat_param, $request:ident : $q:ty| -> $r:ty $body:block) => {
        $crate::ipc::serve_fn::<$q, $r, _>($endpoint, |$badge, $request: $q| -> $r { $body })
    };
}

#[cfg(target_os = "none")]
pub use target::CapEndpoint;

#[cfg(target_os = "none")]
mod target {
    use carv_abi::Message;

    use super::Endpoint;
    use crate::error::{Received, SysError};
    use crate::sys;

    /// An endpoint capability slot in the caller's CSpace.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct CapEndpoint(pub u64);

    impl Endpoint for CapEndpoint {
        fn call(&mut self, message: &mut Message) -> Result<(), SysError> {
            sys::call(self.0, message).map(|_| ())
        }
        fn recv(&mut self, message: &mut Message) -> Result<Received, SysError> {
            sys::recv(self.0, message)
        }
        fn reply_recv(&mut self, message: &mut Message) -> Result<Received, SysError> {
            sys::reply_recv(self.0, message)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::vec::Vec;

    use carv_abi::{Error, MessageInfo};

    use super::*;
    use crate::error::check;

    const ECHO: u64 = 7;

    #[derive(Debug, PartialEq, Eq)]
    struct Echo(u64, u64);

    impl Wire for Echo {
        fn encode(&self) -> Message {
            let mut m = Message {
                label: ECHO,
                info: MessageInfo::new(2, 0).unwrap(),
                ..Message::default()
            };
            m.words[..2].copy_from_slice(&[self.0, self.1]);
            m
        }
        fn decode(m: &Message) -> Option<Self> {
            (m.label == ECHO && m.info.words() == 2 && m.info.caps() == 0)
                .then(|| Echo(m.words[0], m.words[1]))
        }
    }

    /// Runs the handler in the caller's "thread" as the kernel would hand the call over, using
    /// `badge` as the client's badge.
    struct Loopback {
        badge: u64,
        seen: VecDeque<u64>,
    }

    impl Endpoint for Loopback {
        fn call(&mut self, message: &mut Message) -> Result<(), SysError> {
            let mut handler = Doubler;
            dispatch(&mut handler, self.badge, message);
            self.seen.push_back(self.badge);
            Ok(())
        }
        fn recv(&mut self, _: &mut Message) -> Result<Received, SysError> {
            Err(check(Error::InvalidOperation.raw()).unwrap_err())
        }
        fn reply_recv(&mut self, _: &mut Message) -> Result<Received, SysError> {
            Err(check(Error::InvalidOperation.raw()).unwrap_err())
        }
    }

    /// Echo service: returns the request with the words swapped.
    struct Doubler;

    impl Handler for Doubler {
        type Request = Echo;
        type Response = Echo;
        fn handle(&mut self, _badge: u64, request: Echo) -> Echo {
            Echo(request.1, request.0)
        }
    }

    #[test]
    fn client_gets_the_typed_echo() {
        let mut ep = Loopback {
            badge: 5,
            seen: VecDeque::new(),
        };
        let reply: Echo = call(&mut ep, &Echo(1, 2)).unwrap();
        assert_eq!(reply, Echo(2, 1));
    }

    #[test]
    fn undecodable_request_is_bad_request() {
        struct Other;
        impl Wire for Other {
            fn encode(&self) -> Message {
                Message {
                    label: ECHO + 1,
                    ..Message::default()
                }
            }
            fn decode(_: &Message) -> Option<Self> {
                Some(Other)
            }
        }
        let mut ep = Loopback {
            badge: 0,
            seen: VecDeque::new(),
        };
        assert_eq!(
            call::<_, Other, Echo>(&mut ep, &Other).err(),
            Some(IpcError::BadRequest)
        );
    }

    #[test]
    fn undecodable_reply_is_bad_reply() {
        struct Wrong;
        impl Wire for Wrong {
            fn encode(&self) -> Message {
                Message::default()
            }
            fn decode(_: &Message) -> Option<Self> {
                None
            }
        }
        struct Fixed;
        impl Endpoint for Fixed {
            fn call(&mut self, m: &mut Message) -> Result<(), SysError> {
                m.label = 99;
                Ok(())
            }
            fn recv(&mut self, _: &mut Message) -> Result<Received, SysError> {
                unreachable!()
            }
            fn reply_recv(&mut self, _: &mut Message) -> Result<Received, SysError> {
                unreachable!()
            }
        }
        assert_eq!(
            call::<_, Echo, Wrong>(&mut Fixed, &Echo(0, 0)).err(),
            Some(IpcError::BadReply)
        );
    }

    /// A scripted endpoint: each `recv`/`reply_recv` hands the server the next request and
    /// records the reply to the previous one; the script ending makes the loop fail.
    struct Script {
        requests: VecDeque<(u64, Message)>,
        replies: Vec<Message>,
        started: bool,
    }

    impl Script {
        fn next(&mut self, m: &mut Message) -> Result<Received, SysError> {
            let (badge, request) = self
                .requests
                .pop_front()
                .ok_or_else(|| check(Error::Closed.raw()).unwrap_err())?;
            *m = request;
            Ok(Received {
                badge,
                label: request.label,
            })
        }
    }

    impl Endpoint for Script {
        fn call(&mut self, _: &mut Message) -> Result<(), SysError> {
            unreachable!()
        }
        fn recv(&mut self, m: &mut Message) -> Result<Received, SysError> {
            assert!(!self.started, "recv only starts the loop");
            self.started = true;
            self.next(m)
        }
        fn reply_recv(&mut self, m: &mut Message) -> Result<Received, SysError> {
            self.replies.push(*m);
            self.next(m)
        }
    }

    #[test]
    fn serve_loop_replies_to_each_request_with_its_badge() {
        let mut ep = Script {
            requests: VecDeque::from([
                (1, Echo(10, 20).encode()),
                (
                    2,
                    Message {
                        label: 0,
                        ..Message::default()
                    },
                ),
                (3, Echo(5, 6).encode()),
            ]),
            replies: Vec::new(),
            started: false,
        };
        let mut badges = Vec::new();
        let ended = serve!(&mut ep, |badge, req: Echo| -> Echo {
            badges.push(badge);
            Echo(req.0 + 1, req.1 + 1)
        });
        assert_eq!(ended.kind(), Some(Error::Closed));
        assert_eq!(badges, [1, 3]);
        assert_eq!(ep.replies.len(), 3);
        assert_eq!(Echo::decode(&ep.replies[0]), Some(Echo(11, 21)));
        assert_eq!(ep.replies[1].label, BAD_REQUEST);
        assert_eq!(Echo::decode(&ep.replies[2]), Some(Echo(6, 7)));
    }

    #[test]
    fn serve_returns_the_first_recv_error() {
        let mut ep = Script {
            requests: VecDeque::new(),
            replies: Vec::new(),
            started: false,
        };
        assert_eq!(serve(&mut ep, &mut Doubler).kind(), Some(Error::Closed));
    }
}
