#![cfg(feature = "proxy")]
use anyhow::Result;
use http_body_util::BodyExt;
use hyper::{Request, Response};
use kube::{Client, client::Body};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
#[tokio::test]
async fn scoped_grant_and_versioned_removal() -> Result<()> {
    let binding = Arc::new(Mutex::new(None::<Value>));
    let state = binding.clone();
    let client = Client::new(
        tower::service_fn(move |req: Request<Body>| {
            let state = state.clone();
            async move {
                let (head, body) = req.into_parts();
                let bytes = body.collect().await.unwrap().to_bytes();
                let mut record = state.lock().unwrap();
                let path = "/apis/agents.grove/v1alpha1/namespaces/ns/groverolebindings";
                assert!(head.uri.path().starts_with(path));
                let out = match head.method.as_str() {
                    "POST" => {
                        let mut obj: Value = serde_json::from_slice(&bytes).unwrap();
                        assert_eq!(obj["spec"]["subjects"], json!([{"user":"bob"}]));
                        assert_eq!(
                            obj["spec"]["selector"]["matchLabels"],
                            json!({"team":"dev"})
                        );
                        assert_eq!(
                            obj["spec"]["metadata"]["provider"]["local"],
                            "example-model"
                        );
                        obj["metadata"]["resourceVersion"] = json!("17");
                        obj["metadata"]["uid"] = json!("id");
                        *record = Some(obj.clone());
                        obj
                    }
                    "GET" => record.clone().unwrap(),
                    "DELETE" => {
                        let req: Value = serde_json::from_slice(&bytes).unwrap();
                        assert_eq!(
                            req["preconditions"],
                            json!({"uid":"id","resourceVersion":"17"})
                        );
                        record.take().unwrap()
                    }
                    _ => panic!(),
                };
                Ok::<_, std::convert::Infallible>(Response::new(Body::from(
                    serde_json::to_vec(&out).unwrap(),
                )))
            }
        }),
        "other",
    );
    let invoke = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
    grove_proxy_cli::admin(
        client.clone(),
        "ns",
        &invoke("access grant bob --selector team=dev --provider example-model"),
    )
    .await?;
    assert!(
        grove_proxy_cli::admin(
            client.clone(),
            "ns",
            &invoke("access revoke bob --selector team=other")
        )
        .await
        .is_err()
    );
    grove_proxy_cli::admin(
        client,
        "ns",
        &invoke("access revoke bob --selector team=dev"),
    )
    .await?;
    assert!(binding.lock().unwrap().is_none());
    Ok(())
}
