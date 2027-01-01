//! What a step asks of the disk, the network and the loader, and how loud it logs a failure.

use std::path::PathBuf;

use crate::video::codec::install::{
    CodecTarget, FetchError, Verified, fetch_and_install, installed_path, load_api, start_decoder,
    verify_installed,
};
use crate::video::codec::{FailureClass, off_runtime};

/// Whether a failure is news. The same class again is the state the page already shows, and
/// `verr!` is budgeted; a different one is.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Gate {
    Loud,
    Quiet,
}

pub(super) fn log_gate(last: Option<FailureClass>, new: FailureClass) -> Gate {
    if last == Some(new) {
        Gate::Quiet
    } else {
        Gate::Loud
    }
}

/// The supervisor's whole contact with the disk, the network and the loader, which the tests
/// script to run a day in paused time.
pub(super) trait Io: Send + Sync + 'static {
    fn target_known(&self) -> bool;
    /// `None`: the runtime is shutting down.
    fn verify(&self) -> impl Future<Output = Option<Verified>> + Send;
    fn fetch(&self) -> impl Future<Output = Result<PathBuf, FetchError>> + Send;
    /// `None`: the runtime is shutting down.
    fn probe(&self, path: PathBuf) -> impl Future<Output = Option<anyhow::Result<()>>> + Send;
    fn report(&self, gate: Gate, err: anyhow::Error);
}

pub(super) struct OnDisk {
    pub(super) target: Option<&'static CodecTarget>,
}

impl Io for OnDisk {
    fn target_known(&self) -> bool {
        self.target.is_some()
    }

    async fn verify(&self) -> Option<Verified> {
        // `plan` never verifies without a target.
        let target = self.target?;
        off_runtime(move || verify_installed(&installed_path(target), target)).await
    }

    async fn fetch(&self) -> Result<PathBuf, FetchError> {
        // `plan` never fetches without a target; were it to, there is no build to ask for.
        let target = self.target.ok_or(FetchError::NoTarget)?;
        let path = fetch_and_install(target).await?;
        crate::vprintln!("[VIDEO]   Codec installed ({})", path.display());
        Ok(path)
    }

    /// What a decode does first: load the library and start a decoder. Each decode loads its own
    /// copy (`Decoder` takes the API by value); the probe's is dropped here.
    async fn probe(&self, path: PathBuf) -> Option<anyhow::Result<()>> {
        off_runtime(move || {
            let api = load_api(&path)?;
            start_decoder(api)
                .map(drop)
                .map_err(|e| anyhow::anyhow!("starting the H.264 decoder failed: {e}"))
        })
        .await
    }

    fn report(&self, gate: Gate, err: anyhow::Error) {
        match gate {
            Gate::Loud => crate::verr!("[VIDEO]   {err:#}"),
            Gate::Quiet => crate::vprintln!("[VIDEO]   {err:#}"),
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/video/codec/supervisor/io.rs"]
mod tests;
