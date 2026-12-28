use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use airspace_proto::{AskedLimits, Message, Response};
use airspace_server::{Caller, EngineHandle, ServeError};

pub trait Backend: Send + Sync + 'static {
    fn dashboard_token_matches(&self, _token: &str) -> bool {
        false
    }

    fn dashboard_now(&self) -> jiff::Timestamp {
        jiff::Timestamp::now()
    }

    fn dispatch(&self, caller: Caller, request: Message) -> Result<Receiver<Message>, ServeError>;

    fn dispatch_profile_limits(
        &self,
        _caller: Caller,
        _request: Message,
        _limits: AskedLimits,
    ) -> Result<Receiver<Message>, ServeError> {
        let (send, reply) = mpsc::channel();
        let _ = send.send(Message::Response(Response::Error {
            code: "bad_request".into(),
            message: "This backend does not accept custom profile limits".into(),
        }));
        Ok(reply)
    }

    fn dispatch_read(
        &self,
        request: Message,
        _deadline: Instant,
    ) -> Result<Receiver<Message>, ServeError> {
        self.dispatch(Caller::Remote { token: None }, request)
    }
}

impl Backend for EngineHandle {
    fn dashboard_token_matches(&self, token: &str) -> bool {
        EngineHandle::dashboard_token_matches(self, token)
    }

    fn dispatch(&self, caller: Caller, request: Message) -> Result<Receiver<Message>, ServeError> {
        EngineHandle::dispatch(self, caller, request)
    }

    fn dispatch_profile_limits(
        &self,
        caller: Caller,
        request: Message,
        limits: AskedLimits,
    ) -> Result<Receiver<Message>, ServeError> {
        EngineHandle::dispatch_profile_limits(self, caller, request, limits)
    }

    fn dispatch_read(
        &self,
        request: Message,
        deadline: Instant,
    ) -> Result<Receiver<Message>, ServeError> {
        self.dispatch_before(Caller::Remote { token: None }, request, deadline)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum QueryError {
    Unavailable,
    Timeout,
    Refused { code: String, message: String },
}

pub fn query(backend: &Arc<dyn Backend>, request: Message) -> Result<Message, QueryError> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let backend = Arc::clone(backend);
    let (send, dispatched) = mpsc::channel();
    thread::Builder::new()
        .name("airspace-http-dispatch".into())
        .spawn(move || {
            let _ = send.send(backend.dispatch_read(request, deadline));
        })
        .map_err(|_| QueryError::Unavailable)?;

    let reply = receive(&dispatched, deadline)?.map_err(|_| QueryError::Unavailable)?;
    match receive(&reply, deadline)? {
        Message::Response(Response::Error { code, message }) => {
            Err(QueryError::Refused { code, message })
        }
        message => Ok(message),
    }
}

fn receive<T>(receiver: &Receiver<T>, deadline: Instant) -> Result<T, QueryError> {
    match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(message) => Ok(message),
        Err(RecvTimeoutError::Timeout) => Err(QueryError::Timeout),
        Err(RecvTimeoutError::Disconnected) => Err(QueryError::Unavailable),
    }
}
