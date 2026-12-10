//! Streaming LLM client wrapper around `avouch::http`.

use avouch::Delta;
use max_core::item::{ModelOutput, ModelTag, Timing, Usage};
use max_core::run::Request;

pub use avouch::http::Endpoint;

use crate::lower::{Lowered, codec};
use crate::{Error, Options, Pictures};

/// Single-attempt LLM HTTP client for a provider endpoint.
#[derive(Debug)]
pub struct Client(avouch::http::Client);

impl Client {
    /// Creates a client targeting `endpoint`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Connect`] if the underlying HTTP client fails to build.
    pub fn new(endpoint: Endpoint) -> Result<Self, Error> {
        avouch::http::Client::new(endpoint).map(Self)
    }

    /// Dispatches `request` using its model protocol and awaits response headers.
    ///
    /// # Errors
    ///
    /// Returns any error from [`avouch::http::Client::call`].
    pub async fn call(
        &self,
        request: &Request,
        options: &Options,
        pictures: &Pictures,
    ) -> Result<Call, Error> {
        let lowered = Lowered::new(request, options, pictures);
        let codec = codec(request.model.protocol);
        let call = self
            .0
            .call(codec, &lowered.request(request, options))
            .await?;
        Ok(Call {
            call,
            model: request.model.clone(),
        })
    }
}

/// Active streaming model response; dropping cancels the in-flight HTTP request.
#[derive(Debug)]
pub struct Call {
    call: avouch::http::Call,
    model: ModelTag,
}

impl Call {
    /// Constructs a [`Call`] that replays a recorded SSE response stream.
    #[must_use]
    pub fn replay(model: ModelTag, recorded: Vec<u8>) -> Self {
        let call = avouch::http::Call::replay(codec(model.protocol), &model.model, recorded);
        Self { call, model }
    }

    /// Yields the next assistant text delta, skipping reasoning/tool deltas, or
    /// `None` once the stream completes.
    ///
    /// # Errors
    ///
    /// Returns any error from [`avouch::http::Call::next`].
    pub async fn next(&mut self) -> Result<Option<String>, Error> {
        loop {
            match self.call.next().await? {
                Some(Delta::Text(text)) => return Ok(Some(text)),
                Some(_) => {}
                None => return Ok(None),
            }
        }
    }

    /// Returns elapsed request timing metrics (finalized once [`Call::next`]
    /// returns `None`).
    #[must_use]
    pub fn timing(&self) -> Timing {
        let timing = self.call.timing();
        Timing {
            first: timing.first,
            took: timing.took,
            quiet: timing.quiet,
        }
    }

    /// Consumes the completed stream and returns the assembled [`ModelOutput`].
    ///
    /// # Errors
    ///
    /// Returns any error from [`avouch::http::Call::finish`].
    pub fn finish(self) -> Result<ModelOutput, Error> {
        Ok(crate::output(self.call.finish()?, &self.model))
    }
}

/// What a response that was passed on unread cost: `recorded` is its SSE
/// stream, read as `model`'s protocol reads it. `None` if the provider
/// didn't say, or the stream isn't one the protocol sends.
pub async fn metered(model: ModelTag, recorded: Vec<u8>) -> Option<Usage> {
    let mut call = Call::replay(model, recorded);
    loop {
        match call.next().await {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(error) => return error.usage().map(crate::usage),
        }
    }
    match call.finish() {
        Ok(output) => Some(output.usage),
        Err(error) => error.usage().map(crate::usage),
    }
}

#[cfg(test)]
mod tests;
