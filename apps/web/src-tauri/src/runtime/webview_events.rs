//! The actor's line to the webview: one `tauri::ipc::Channel`.
//!
//! Every event the actor sends the webview — `component-events`,
//! `node-diagnostic`, `audio-request`, `llm-request`, `runtime-crashed` — goes
//! through the one channel the webview attached with `runtime_events_attach`,
//! as a [`Message`] `{ event, payload }`. One channel for all of them, because
//! the channel is what keeps them in order: Tauri sends a large message
//! (8 kB of JSON or more) by a fetch the webview makes, which completes after a
//! later small one is evaluated, and the webview's `Channel` puts them back in
//! the order they were sent by their index. Two transports would not.
//!
//! A channel also costs the webview less than a global event: Tauri's `emit`
//! evaluates the payload as a JavaScript object literal inside a dispatch
//! function, and a large channel message is a `JSON.parse` instead
//! (`docs/perf/06-desktop-ipc-batch.md`, "Transport").
//!
//! - **No channel, no message.** Until a page attaches, and after it detaches
//!   or is gone, events are dropped — as a global event with no listener is.
//! - **The last attach wins.** A page that attaches replaces the channel before
//!   it; dropping that one tells its page the channel ended.
//! - **A send that fails is dropped.** A closed or reloading webview makes the
//!   send an error, never a panic.

use crate::runtime::host::HostEvents;
use serde::Serialize;
use std::sync::{Arc, Mutex, PoisonError};
use tauri::ipc::{Channel, InvokeResponseBody};

/// One event on the channel: the shape `DesktopRuntimeHost` dispatches on.
#[derive(Serialize)]
struct Message<'a, S> {
    event: &'a str,
    payload: S,
}

/// The webview's attached channel, shared by the actor (which sends) and the
/// attach/detach commands. Cheap to clone.
#[derive(Clone, Default)]
pub struct WebviewEvents {
    attached: Arc<Mutex<Option<Channel>>>,
}

impl WebviewEvents {
    /// Send everything from now on to `channel`, in place of any channel before.
    pub fn attach(&self, channel: Channel) {
        let replaced = self.lock().replace(channel);
        // Dropped outside the lock: a channel's drop tells its page it ended.
        drop(replaced);
    }

    /// Stop sending to the channel `id`. `false`, changing nothing, when a
    /// different channel (a later attach) is the attached one.
    #[allow(clippy::must_use_candidate)]
    pub fn detach(&self, id: u32) -> bool {
        let mut attached = self.lock();
        if attached.as_ref().map(Channel::id) != Some(id) {
            return false;
        }
        let detached = attached.take();
        drop(attached);
        drop(detached);
        true
    }

    /// The page is gone (a reload): nothing it attached is listening.
    pub fn page_gone(&self) {
        let detached = self.lock().take();
        drop(detached);
    }

    /// Whether a channel is attached.
    #[must_use]
    pub fn is_attached(&self) -> bool {
        self.lock().is_some()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Channel>> {
        self.attached.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl HostEvents for WebviewEvents {
    fn emit<S: Serialize + Clone>(&self, event: &str, payload: S) {
        // Held across the send: an attach waits for the message in flight, so
        // no message goes to a channel after the one replacing it got any.
        let attached = self.lock();
        let Some(channel) = attached.as_ref() else { return };
        let json = match serde_json::to_string(&Message { event, payload }) {
            Ok(json) => json,
            Err(error) => {
                log::warn!("[webview-events] {event} not serializable: {error}");
                return;
            }
        };
        if let Err(error) = channel.send(InvokeResponseBody::Json(json)) {
            log::debug!("[webview-events] {event} not delivered: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    type Inbox = Arc<Mutex<Vec<Value>>>;

    /// A channel whose messages land in the returned inbox, parsed.
    fn recording_channel() -> (Channel, Inbox) {
        let inbox: Inbox = Arc::default();
        let sink = inbox.clone();
        let channel = Channel::new(move |body| {
            let InvokeResponseBody::Json(json) = body else { panic!("a JSON message") };
            sink.lock().unwrap().push(serde_json::from_str(&json).unwrap());
            Ok(())
        });
        (channel, inbox)
    }

    fn names(inbox: &Inbox) -> Vec<String> {
        inbox.lock().unwrap().iter().map(|m| m["event"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn every_event_goes_through_the_one_channel_in_the_order_emitted() {
        let events = WebviewEvents::default();
        let (channel, inbox) = recording_channel();
        events.attach(channel);

        events.emit("component-events", json!([{ "sequence": 1 }, { "sequence": 2 }]));
        events.emit("node-diagnostic", json!({ "nodeId": "a" }));
        events.emit("component-events", json!([{ "sequence": 3 }]));
        events.emit("runtime-crashed", json!({ "message": "boom" }));

        assert_eq!(names(&inbox), ["component-events", "node-diagnostic", "component-events", "runtime-crashed"]);
        let first = &inbox.lock().unwrap()[0];
        assert_eq!(first, &json!({ "event": "component-events", "payload": [{ "sequence": 1 }, { "sequence": 2 }] }));
    }

    #[test]
    fn with_no_channel_attached_an_event_is_dropped() {
        let events = WebviewEvents::default();
        events.emit("component-events", json!([]));
        assert!(!events.is_attached());
    }

    #[test]
    fn an_attach_replaces_the_channel_before_it() {
        let events = WebviewEvents::default();
        let (old, old_inbox) = recording_channel();
        let (new, new_inbox) = recording_channel();
        events.attach(old);
        events.emit("node-diagnostic", json!(1));
        events.attach(new);
        events.emit("node-diagnostic", json!(2));

        assert_eq!(old_inbox.lock().unwrap().len(), 1, "nothing after it was replaced");
        assert_eq!(new_inbox.lock().unwrap()[0]["payload"], json!(2));
    }

    #[test]
    fn a_stale_detach_leaves_the_later_channel_attached() {
        // A retired page's detach can arrive after its successor attached.
        let events = WebviewEvents::default();
        let (old, _) = recording_channel();
        let (new, new_inbox) = recording_channel();
        let old_id = old.id();
        let new_id = new.id();
        events.attach(old);
        events.attach(new);

        assert!(!events.detach(old_id));
        events.emit("node-diagnostic", json!(1));
        assert_eq!(new_inbox.lock().unwrap().len(), 1);

        assert!(events.detach(new_id));
        events.emit("node-diagnostic", json!(2));
        assert_eq!(new_inbox.lock().unwrap().len(), 1, "nothing after its detach");
        assert!(!events.detach(new_id), "detached once");
    }

    #[test]
    fn a_page_that_is_gone_gets_nothing_more() {
        let events = WebviewEvents::default();
        let (channel, inbox) = recording_channel();
        events.attach(channel);
        events.page_gone();
        events.emit("component-events", json!([]));
        assert!(inbox.lock().unwrap().is_empty());
        assert!(!events.is_attached());
    }

    #[test]
    fn a_failed_send_is_dropped_and_the_next_one_still_goes() {
        // A webview that is closing or reloading fails the eval behind a send.
        let events = WebviewEvents::default();
        let calls = Arc::new(Mutex::new(0));
        let counted = calls.clone();
        events.attach(Channel::new(move |_| {
            let mut calls = counted.lock().unwrap();
            *calls += 1;
            if *calls == 1 {
                Err(tauri::Error::WebviewNotFound)
            } else {
                Ok(())
            }
        }));
        events.emit("component-events", json!([]));
        events.emit("component-events", json!([]));
        assert_eq!(*calls.lock().unwrap(), 2);
    }
}
