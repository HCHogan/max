//! A model call: the core's request sent through avouch's client, its
//! text read as it streams, and what it came to.

use avouch::Delta;
use max_core::item::{ModelOutput, ModelTag, Timing};
use max_core::run::Request;

pub use avouch::http::Endpoint;

use crate::lower::{Lowered, codec};
use crate::{Error, Options, Pictures};

/// A provider's client: one call, one attempt.
#[derive(Debug)]
pub struct Client(avouch::http::Client);

impl Client {
    /// A client for `endpoint`.
    ///
    /// # Errors
    ///
    /// [`Error::Connect`] if the HTTP client can't be made.
    pub fn new(endpoint: Endpoint) -> Result<Self, Error> {
        avouch::http::Client::new(endpoint).map(Self)
    }

    /// Sends the request, in the protocol of its model, and waits for the
    /// response to start.
    ///
    /// # Errors
    ///
    /// As [`avouch::http::Client::call`].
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

/// A response on its way in. Dropping it cancels the call.
#[derive(Debug)]
pub struct Call {
    call: avouch::http::Call,
    model: ModelTag,
}

impl Call {
    /// A response recorded earlier, read as if it were arriving.
    #[must_use]
    pub fn replay(model: ModelTag, recorded: Vec<u8>) -> Self {
        let call = avouch::http::Call::replay(codec(model.protocol), &model.model, recorded);
        Self { call, model }
    }

    /// The next text the model wrote, to be said, or `None` once no more
    /// is coming. Reasoning isn't said.
    ///
    /// # Errors
    ///
    /// As [`avouch::http::Call::next`].
    pub async fn next(&mut self) -> Result<Option<String>, Error> {
        loop {
            match self.call.next().await? {
                Some(Delta::Text(text)) => return Ok(Some(text)),
                Some(_) => {}
                None => return Ok(None),
            }
        }
    }

    /// How the call has gone in time; once [`Call::next`] has returned
    /// `None`, how it went.
    #[must_use]
    pub fn timing(&self) -> Timing {
        let timing = self.call.timing();
        Timing {
            first: timing.first,
            took: timing.took,
            quiet: timing.quiet,
        }
    }

    /// What the model produced, once [`Call::next`] has returned `None`.
    ///
    /// # Errors
    ///
    /// As [`avouch::http::Call::finish`].
    pub fn finish(self) -> Result<ModelOutput, Error> {
        Ok(crate::output(self.call.finish()?, &self.model))
    }
}

#[cfg(test)]
mod tests;
