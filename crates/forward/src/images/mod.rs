//! Temporary entry points until the native JSON handlers are connected.
use http::StatusCode;

pub(crate) async fn generations() -> StatusCode {
    StatusCode::NOT_IMPLEMENTED
}

pub(crate) use generations as edits;
