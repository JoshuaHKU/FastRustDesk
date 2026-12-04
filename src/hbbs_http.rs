use hbb_common::ResultType;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

#[cfg(feature = "flutter")]
pub mod account;
pub mod downloader;
// FastRustDesk 1.6.0: FastRDServer device API (signed heartbeat/audit, wake proxy).
#[cfg(not(target_os = "ios"))]
pub mod fast_api;
// FastRustDesk 1.8: sealed login and the signalling credential (all platforms).
pub mod fast_auth;
mod http_client;
pub mod record_upload;
pub mod sync;
pub use http_client::{
    api_ca_pem, create_api_client, create_api_client_async, create_http_client_async,
    create_http_client_async_with_url_strict, create_http_client_with_url,
    create_http_client_with_url_strict, get_url_for_tls,
};

#[derive(Debug)]
pub enum HbbHttpResponse<T> {
    ErrorFormat,
    Error(String),
    DataTypeFormat,
    Data(T),
}

impl<T: DeserializeOwned> HbbHttpResponse<T> {
    pub fn parse(body: &str) -> ResultType<Self> {
        let map = serde_json::from_str::<Map<String, Value>>(body)?;
        if let Some(error) = map.get("error") {
            if let Some(err) = error.as_str() {
                Ok(Self::Error(err.to_owned()))
            } else {
                Ok(Self::ErrorFormat)
            }
        } else {
            match serde_json::from_value(Value::Object(map)) {
                Ok(v) => Ok(Self::Data(v)),
                Err(_) => Ok(Self::DataTypeFormat),
            }
        }
    }
}
