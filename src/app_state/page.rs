//! The main document now running: its user, and how far its plugin loading went.

use std::collections::HashMap;

/// The session and the main document a piece of plugin work was started for. Neither outlives a
/// change: a logout bumps the epoch, a reload or a navigation the page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ticket {
    pub(crate) epoch: u64,
    pub(crate) page: u64,
    /// How many times a page signed out: work started before the page reported no user is not
    /// for the page after it, though the document and the session both stayed.
    pub(crate) signed_out: u64,
}

/// What the running document said of its user. It lives with the document: a new one starts
/// unreported.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PageUser {
    #[default]
    Unreported,
    /// TIDAL's page cleared its session: it shows the sign-in screen, whatever Rust still holds.
    SignedOut,
}

/// What a main document holds of the plugin loading, gone with it. A reload keeps the session but
/// not one plugin of the page: work started for the old document must neither run in the new one,
/// before it pinned the host modules its plugins resolve through, nor be counted there.
#[derive(Default)]
pub(crate) struct PagePhase {
    generation: u64,
    user: PageUser,
    /// Counts the sign-outs, never reset: a ticket taken before one never equals one after.
    sign_outs: u64,
    /// How the last load pass of this page ended. The last one wins: a later pass that could not
    /// load everything takes back what an earlier one vouched for.
    pass_end: PassEnd,
    /// The plugins a pass left waiting on a store move's answer, url to name.
    waiting: HashMap<String, String>,
}

#[derive(Default)]
enum PassEnd {
    #[default]
    Pending,
    Completed(Ticket),
    Incomplete(Ticket),
}

/// What a page's load passes stand for, asked under one ticket.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PassStood {
    /// No pass of this ticket ended yet: the pass to come reads the rows itself.
    NotYet,
    /// Every enabled plugin was tried: the ones not failed are live, parked on a store move, or
    /// kept on without running and told why.
    Completed,
    /// A pass ended without trying every plugin, or was refused: nothing loads the rest here.
    Incomplete,
}

impl PagePhase {
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// A new main document: nothing of the old one carries over.
    pub(crate) fn next(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.pass_end = PassEnd::Pending;
        self.waiting.clear();
        self.user = PageUser::Unreported;
        self.generation
    }

    /// The page reported no user. True only on the first report of a document: a second clear
    /// changes nothing, and moves no ticket.
    pub(crate) fn sign_out(&mut self) -> bool {
        if self.user == PageUser::SignedOut {
            return false;
        }
        self.user = PageUser::SignedOut;
        self.sign_outs = self.sign_outs.wrapping_add(1);
        true
    }

    /// The same document left its sign-in screen for the app: what it reported no longer holds.
    pub(crate) fn user_returned(&mut self) {
        self.user = PageUser::Unreported;
    }

    pub(crate) fn user(&self) -> PageUser {
        self.user
    }

    pub(crate) fn sign_outs(&self) -> u64 {
        self.sign_outs
    }

    pub(crate) fn mark_loaded(&mut self, ticket: Ticket) {
        self.pass_end = PassEnd::Completed(ticket);
    }

    pub(crate) fn mark_incomplete(&mut self, ticket: Ticket) {
        self.pass_end = PassEnd::Incomplete(ticket);
    }

    pub(crate) fn pass_stood(&self, ticket: Ticket) -> PassStood {
        match self.pass_end {
            PassEnd::Completed(of) if of == ticket => PassStood::Completed,
            PassEnd::Incomplete(of) if of == ticket => PassStood::Incomplete,
            _ => PassStood::NotYet,
        }
    }

    pub(crate) fn wait(&mut self, plugins: HashMap<String, String>) {
        self.waiting.extend(plugins);
    }

    pub(crate) fn take_waiting(&mut self) -> HashMap<String, String> {
        std::mem::take(&mut self.waiting)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/app_state/page.rs"]
mod tests;
