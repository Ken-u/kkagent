pub mod catalog;
pub mod first_token_gate;
pub mod http_error;
pub mod openai_responses;
pub mod provider;
#[cfg(feature = "reqwest")]
pub mod reqwest_transport;
pub mod stream;
pub mod transport;
pub mod types;

pub use catalog::{
    builtin_catalog, lookup as lookup_model, prefers_responses_api, ModelCapabilityEntry,
};
pub use http_error::{
    response_error, stream_error_event, transport_error, FirstTokenTimeoutError, LlmHttpError,
    FIRST_TOKEN_TIMEOUT_MARKER,
};
pub use openai_responses::openai_responses_stream;
pub use provider::*;
#[cfg(feature = "reqwest")]
pub use reqwest_transport::ReqwestTransport;
pub use stream::*;
pub use transport::{
    installed_http_transport, set_http_transport, ByteStream, HttpClient, HttpRequest,
    HttpResponse, HttpTimeouts, HttpTransport, TransportError,
};
pub use types::*;
