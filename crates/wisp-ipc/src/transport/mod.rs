use std::{io, time::Duration};

use crate::endpoint::Endpoint;

#[cfg(windows)]
mod pipe;
#[cfg(windows)]
use pipe as platform;
#[cfg(unix)]
mod unix_socket;
#[cfg(unix)]
use unix_socket as platform;

pub(crate) use platform::{ClientStream, ServerStream};

#[derive(Debug)]
pub(crate) enum BindError {
    InUse,
    Io(io::Error),
}

#[derive(Debug)]
pub(crate) enum ConnectError {
    Unavailable(io::Error),
    #[cfg_attr(not(windows), allow(dead_code))]
    Untrusted,
    Io(io::Error),
}

pub struct Listener {
    inner: platform::PlatformListener,
    endpoint: Endpoint,
}

impl Listener {
    pub(crate) fn bind(endpoint: &Endpoint) -> Result<Self, BindError> {
        Ok(Self {
            inner: platform::PlatformListener::bind(endpoint.address())?,
            endpoint: endpoint.clone(),
        })
    }

    pub(crate) async fn accept(&mut self) -> io::Result<ServerStream> {
        self.inner.accept().await
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }
}

pub(crate) async fn connect(
    endpoint: &Endpoint,
    timeout: Duration,
) -> Result<ClientStream, ConnectError> {
    platform::connect(endpoint.address(), timeout).await
}
