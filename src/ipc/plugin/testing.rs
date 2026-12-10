//! Test-only helpers for IPC handlers that answer through an `IpcCallback`.

use std::sync::{Arc, Mutex};

use crate::app_state::IpcCallback;

/// The answers a query got, as the page would read them: a failure's code and message, 200 and
/// the body for a success.
#[derive(Default)]
pub(crate) struct Heard(Mutex<Vec<(i32, String)>>);

impl Heard {
    /// A callback to hand the handler, and the record it answers into.
    pub(crate) fn callback() -> (IpcCallback, Arc<Mutex<Heard>>) {
        let heard = Arc::new(Mutex::new(Heard::default()));
        (heard.clone(), heard)
    }

    pub(crate) fn answers(heard: &Mutex<Heard>) -> Vec<(i32, String)> {
        let heard = heard.lock().unwrap_or_else(|e| e.into_inner());
        heard.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl cef::wrapper::message_router::BrowserSideCallback for Heard {
    fn success_str(&self, response: &str) {
        let mut answers = self.0.lock().unwrap_or_else(|e| e.into_inner());
        answers.push((200, response.to_owned()));
    }
    fn success_binary(&self, _data: &[u8]) {}
    fn failure(&self, error_code: i32, error_message: &str) {
        let mut answers = self.0.lock().unwrap_or_else(|e| e.into_inner());
        answers.push((error_code, error_message.to_owned()));
    }
}
