//! Remember which engine was current when the user requested a mutation. Watching
//! only after dequeue would miss a stop and restart while the request waited (GH-314).

use tokio::sync::{mpsc, watch};

pub struct Sender<T> {
    messages: mpsc::UnboundedSender<Queued<T>>,
    engine: watch::Receiver<bool>,
}

pub struct Queued<T> {
    pub(crate) command: T,
    pub(super) engine: watch::Receiver<bool>,
}

impl<T> Queued<T> {
    pub(super) fn stale(&self) -> bool {
        self.engine.has_changed().unwrap_or(true)
    }
}

pub type Receiver<T> = mpsc::UnboundedReceiver<Queued<T>>;

pub fn channel<T>(engine: &watch::Receiver<bool>) -> (Sender<T>, Receiver<T>) {
    let (messages, receiver) = mpsc::unbounded_channel();
    let sender = Sender {
        messages,
        engine: engine.clone(),
    };
    (sender, receiver)
}

impl<T> Sender<T> {
    pub fn send(&self, command: T) -> Result<(), mpsc::error::SendError<T>> {
        let mut engine = self.engine.clone();
        drop(engine.borrow_and_update());
        self.messages
            .send(Queued { command, engine })
            .map_err(|error| mpsc::error::SendError(error.0.command))
    }
}
