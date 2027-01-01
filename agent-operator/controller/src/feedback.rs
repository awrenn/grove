use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

// Only deliberately public validation hints cross the tool boundary.
// Database, Kubernetes and authorization errors may contain private data.
#[derive(Debug)]
pub enum Invalid {
    Input(&'static str),
    Bitmap(String),
    Capacity,
    RunHopsExhausted,
    MessageHopsExhausted,
}
impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Input(s) => s,
            Self::Bitmap(s) => s,
            Self::RunHopsExhausted => "This run has no message hops left. Do not retry sending or replying during this run.",
            Self::MessageHopsExhausted => "This message has no hops left. Do not retry replying to or forwarding it.",
            Self::Capacity => "Wait for one of the three active child runs to finish.",
        })
    }
}
impl std::error::Error for Invalid {}

pub fn failure(error: anyhow::Error) -> Response {
    use agent_operator::store::Error as StoreError;
    if let Some(problem) = error.downcast_ref::<Invalid>() {
        let (status, code) = match problem {
            Invalid::Input(_) => (StatusCode::UNPROCESSABLE_ENTITY, "invalid_input"),
            Invalid::Bitmap(_) => (StatusCode::UNPROCESSABLE_ENTITY, "invalid_bitmap"),
            Invalid::RunHopsExhausted => (StatusCode::UNPROCESSABLE_ENTITY, "run_hops_exhausted"),
            Invalid::MessageHopsExhausted => {
                (StatusCode::UNPROCESSABLE_ENTITY, "message_hops_exhausted")
            }
            Invalid::Capacity => (StatusCode::TOO_MANY_REQUESTS, "rate_limit"),
        };
        return (
            status,
            Json(json!({"diagnostic":code,"message":problem.to_string()})),
        )
            .into_response();
    }
    if let Some(kube::Error::Api(e)) = error.downcast_ref::<kube::Error>() {
        if e.code == 409 {
            return StatusCode::CONFLICT.into_response();
        }
    }
    let database_failure = matches!(error.downcast_ref::<StoreError>(), Some(StoreError::Sql(_)))
        || error
            .downcast_ref::<rusqlite::Error>()
            .is_some_and(|e| !matches!(e, rusqlite::Error::QueryReturnedNoRows));
    if database_failure
        || error.is::<kube::Error>()
        || error.is::<std::io::Error>()
        || error.is::<git2::Error>()
    {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    StatusCode::FORBIDDEN.into_response()
}
